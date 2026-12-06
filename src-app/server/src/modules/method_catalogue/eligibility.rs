//! ITEM-3 — the matching engine (PROV-MC-5/7): the standard-id rule port
//! (data.py `parse_standard_ids` / `is_companion` / `required_marker_match`,
//! DEC-5/INV-2) and the app-level eligibility engine over the typed inventory
//! and preview requests.
//!
//! ## The rule port (DEC-5)
//!
//! `dev/code/benchmark/runner/data.py` lines 131-160 are the reference; the
//! regexes below are verbatim copies and the match function mirrors its
//! `required_marker_match` (the same `ok / matched_ids / missing_ids /
//! features / fraction / reason` shape). Port fidelity is locked by unit
//! fixtures whose expected values were produced by running data.py on the same
//! strings (TEST-MC-1/2/3). Two deliberate input-contract notes:
//!
//! - the port takes a [`UnitMarkerRow`] whose `dataset_features` are the
//!   unit's candidate features, ALREADY stripped of companions
//!   (`__detected`/`__lod`) — data.py's caller filters `is_companion` before
//!   calling the match, so the filter lives on the caller side here too
//!   ([`is_companion`] is the port of that predicate);
//! - the port's `features` argument is the unit's candidate feature list, not
//!   the whole file (a row of another modality is excluded, exactly like the
//!   reference).
//!
//! ## The eligibility engine (DEC-6, PROV-MC-5)
//!
//! Pure functions over [`Catalogue`] + request; no I/O (the module is
//! stateless, DEC-9, and the engine is replayed in-process by the execution
//! engine — one code path with the HTTP surface, ITEM-5) plus ONE runtime
//! stage ([`runtime_stages`], the two halves in one place so the HTTP seat
//! and the run-start seam cannot drift): [`with_runtime_env`] rejoins the
//! pure verdicts with the app's published environment set
//! ([`runtime_env_available`] — the images list's host-arch entry, from the
//! same method list as the catalogue), because a method with no published
//! environment can never start (CM-1) and the screens must not offer it;
//! [`with_runner`] then marks every verdict `cannot_run` +
//! [`ReasonCode::RunnerUnavailable`] when no method can run at all (Windows:
//! WSL 2 missing, too old or turned off, or the app's WSL runtime missing or
//! its run folder not creatable — `methods_cannot_run_here` in
//! `sandbox::config`, the OnceLock boot flags, never a per-request
//! `wsl.exe` spawn). The production entry points ([`eligibility`],
//! [`eligibility_for_runtime`]) apply the stage; the pure engines are the
//! test seam and the provider bedrock.
//!
//! Status lattice per method:
//! - A retired method (`runnable: false`) is left out of every answer: it has
//!   no verdict and is not counted in the totals.
//! - `cannot_run` when a hard requirement fails: no published environment
//!   ([`ReasonCode::EnvImageMissing`], the runtime stage), a required marker
//!   absent ([`ReasonCode::RequiredMarkerMissing`]) or an unchecked board
//!   group (preview only, [`ReasonCode::MarkerGroupMissing`]), the detection
//!   call absent ([`ReasonCode::DetectionCallMissing`]), the required
//!   covariate block absent ([`ReasonCode::CovariateRequiredUnmet`]), a
//!   present marker's unit family differs from the vocabulary's
//!   ([`ReasonCode::UnitMismatch`]), the outcome availability checks fail
//!   ([`ReasonCode::ResponseLabelMissing`] /
//!   [`ReasonCode::SurvivalOutcomeMissing`] / [`ReasonCode::TaskIncompatible`]),
//!   or NO patient is eligible (the draw coverage leaves nobody — CM-6's
//!   "0 of N" is a Cannot run, never a selectable Can run for some).
//! - `can_run_some` when the markers are there but the draw coverage leaves
//!   patients out ([`ReasonCode::MinDrawsUnmet`] /
//!   [`ReasonCode::DecisionDayUnmet`]).
//! - `can_run` when every patient of the file meets the method's draw rule.
//!
//! Two interpretation notes (recorded in the PLAN's implementation notes, see
//! DRIFT-1 ITEM-3):
//!
//! - **Coverage is draw-presence based on the inventory's per-patient counts.**
//!   The inventory carries per-MARKER counts (`baseline_draws` +
//!   `ontreatment_draws` per patient), not per-day unions, so the engine's
//!   per-patient draw count across the method's markers is the MAX of the
//!   markers' counts (a visit row carries every marker measured at that
//!   visit, so method markers coincide; the max is the least-committal union).
//!   A patient whose values are all after the decision day has (0, 0) counts
//!   (or no entry at all) and is counted by the decision-day reason. When the
//!   per-patient lists are omitted, the engine falls back to the marker-level
//!   counts and reports the draw-PRESENCE cohort (baseline + at least one
//!   on-treatment value) as the eligible set — the exactly-N-draws part needs
//!   the per-patient lists and is not verified in the fallback. The
//!   (validator-built) inventory always carries the lists; the fallback
//!   exists for truncated posts.
//! - **`COVARIATE_MISSING` has no distinct trigger with the current facts.**
//!   The catalogue facts name covariate MODE only (`none` / `optional` /
//!   `required`) — no method fact names a specific covariate column — so a
//!   file posting an empty covariate block IS the required-covariate absence
//!   case ([`ReasonCode::CovariateRequiredUnmet`]); the code stays in the
//!   closed PROV-MC-5 vocabulary and its trigger lands with a covariate-name
//!   fact. (The reason-code contract is fixed at 21; a consumer renderer can
//!   still switch over all of them exhaustively.)
//!
//! ## The method filters (disease, treatment, what to predict)
//!
//! The eligibility requests may carry the user's method filters (see
//! [`types::MethodFilters`] — the preview flattens them, the inventory nests
//! them as `filters`). An absent answer (or an empty treatment tick list) means
//! "any": no filter, exactly the verdicts a request without the fields gives.
//! The three new hard reason codes — [`ReasonCode::DiseaseNotMatched`],
//! [`ReasonCode::TreatmentNotMatched`], [`ReasonCode::OutcomeNotMatched`] —
//! are pushed in that order, BEFORE the marker/schedule reasons, and make the
//! verdict `cannot_run`. A method is also offered under a choice by the
//! outputs it declares (see [`serves_group`]). An answer id outside the
//! catalogue's `filter_options`
//! is [`MethodFilterError`] (the HTTP surface's `422 UNKNOWN_DISEASE_GROUP` /
//! `UNKNOWN_TREATMENT_CLASS`), never a silent "any". The in-process seams
//! ([`eligibility`], [`eligibility_ignoring_filters`]) never apply the answers:
//! they only choose which methods are OFFERED on the screens, not what a run
//! can compute.
//!
//! `estimated_seconds`/`estimate_quality` on each method verdict use the
//! DEC-7 estimate shape (`base_seconds_per_fold × patients/150 × 4/cpus`,
//! with the eligibility path resolving the same effective CPU count the run
//! will use — [`estimate::host_cpus`], the ONE source of CM-7; the estimate
//! endpoint's cpus parameter is ITEM-4's surface, built on the same
//! [`estimate_seconds_for`] helper).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::modules::execution_engine::envmanifest::{EnvArch, EnvManifest};
use crate::modules::execution_engine::marker_rank::{self, PlanRefusal};
use crate::modules::execution_engine::predictions::declares;
use crate::modules::method_catalogue::calibration;
use crate::modules::method_catalogue::estimate::host_cpus;
use crate::modules::method_list::MethodList;
use crate::modules::method_catalogue::types::{
    Catalogue, CovariateMode, Coverage, DiseaseScope, EligibilityRequest, EligibilityResponse,
    EligibilityStatus, FileOutcomes, InventoryEligibilityRequest, InventoryMarker, MarkerKind,
    MatchMode,
    Method, MethodEligibility, MinDraws, MissingGroup, MissingMarker, MethodFilters, MethodGroup,
    PreviewEligibilityRequest, Reason, ReasonCode, RequiredMarker, RequiredMarkers, FilterOptions,
    StandardId, TreatmentConfidence, TimingQuality, UnitFamily, VocabularyMarker,
    DEFAULT_ESTIMATE_CPUS,
};

/// The estimate reference cohort (DEC-7: the board's example cohort).
pub const REFERENCE_PATIENTS: u32 = 150;

/// The estimate reference CPU count (DEC-7: the standard per-job cap; the
/// eligibility path's own rows now resolve the host count through
/// [`estimate::host_cpus`] — the same ONE source the run uses — while this
/// reference constant stays the estimate helper's zero/undefined guard and
/// the model-list paths' documented reference).
pub const REFERENCE_CPUS: u32 = 4;

/// The data.py reason string for an unmatched required-marker set — kept
/// verbatim: the port's `reason` field is that module's string, and a
/// consumer that needs copy renders its own text (DEC-6).
pub const REQUIRED_MARKERS_NOT_MEASURED: &str = "required markers not measured";

// ─────────────────────────────────────────────────────────────────────────────
// The method filters (disease, treatment classes, what to predict)
// ─────────────────────────────────────────────────────────────────────────────

/// The solid-tumour disease-category id of `filter_options`'s
/// `disease_categories`: the category an `any-solid-tumour` method applies
/// to, and one of the two categories an `any-cancer` method applies to. The
/// app's filter-options vocabulary names it `Solid tumours` (the wording of
/// the schema-2 filter_options vocabulary the catalogue carries); the constant
/// keeps the `any-solid-tumour`/`any-cancer` scopes tied to the category id
/// rather than to a positional index — say, if the data renames it, the scope
/// names stay.
pub const SOLID_TUMOUR_CATEGORY: &str = "Solid tumours";

/// The blood-cancer disease-category id of `filter_options`'s
/// `disease_categories`: the second category an `any-cancer` method applies
/// to (an `any-solid-tumour` method does NOT). The vocabulary names it
/// `Blood cancers`; see [`SOLID_TUMOUR_CATEGORY`] for the naming contract.
pub const BLOOD_CANCER_CATEGORY: &str = "Blood cancers";

/// The eligibility engine's ONE failure variant: a method filter that names a
/// node or a treatment-class id outside the catalogue's `filter_options`
/// vocabulary. An unknown answer is an ERROR (the HTTP surface maps it to a
/// `422 UNKNOWN_DISEASE_GROUP` / `UNKNOWN_TREATMENT_CLASS`), never a silent
/// "any" — a stale screen vocabulary must not silently widen the fit count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MethodFilterError {
    /// The answered disease node id is neither a disease, a child, nor a
    /// category of `filter_options.disease_categories`.
    UnknownDiseaseGroup(String),
    /// A ticked treatment-class id is not an id of
    /// `filter_options.treatment_classes`.
    UnknownTreatmentClass(String),
}

impl MethodFilterError {
    /// The named wire code (the `error_code` of the HTTP 422).
    pub fn code(&self) -> &'static str {
        match self {
            MethodFilterError::UnknownDiseaseGroup(_) => "UNKNOWN_DISEASE_GROUP",
            MethodFilterError::UnknownTreatmentClass(_) => "UNKNOWN_TREATMENT_CLASS",
        }
    }
}

impl std::fmt::Display for MethodFilterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MethodFilterError::UnknownDiseaseGroup(id) => write!(
                f,
                "unknown disease group `{id}`: not a disease, a child or a category \
                 of the filter options"
            ),
            MethodFilterError::UnknownTreatmentClass(id) => {
                write!(f, "unknown treatment class `{id}`")
            }
        }
    }
}

impl std::error::Error for MethodFilterError {}

/// A resolved view of `Catalogue::filter_options` for the method filters: every
/// node id (disease, child) maps to the category it is listed under; a child
/// maps to its parent disease; a disease carries its children. The loader's
/// uniqueness checks make every lookup unambiguous.
#[derive(Debug, Default)]
struct FilterOptionsIndex<'a> {
    /// node id (disease or child) → category id.
    category_of: BTreeMap<&'a str, &'a str>,
    /// child id → parent disease id (a disease has no parent).
    parent_of: BTreeMap<&'a str, &'a str>,
    /// disease id → its children.
    children_of: BTreeMap<&'a str, Vec<&'a str>>,
    /// category ids.
    categories: BTreeSet<&'a str>,
}

fn filter_options_index(so: &FilterOptions) -> FilterOptionsIndex<'_> {
    let mut index = FilterOptionsIndex::default();
    for cat in &so.disease_categories {
        index.categories.insert(cat.id.as_str());
        for d in &cat.diseases {
            index.category_of.insert(d.id.as_str(), cat.id.as_str());
            index.children_of.insert(d.id.as_str(), d.children.iter().map(String::as_str).collect());
            for child in &d.children {
                index.category_of.insert(child.as_str(), cat.id.as_str());
                index.parent_of.insert(child.as_str(), d.id.as_str());
            }
        }
    }
    index
}

/// The category a node id belongs to: the category it is listed under (a
/// disease or a child), or the node itself when it IS a category id.
fn node_category<'a>(index: &'a FilterOptionsIndex<'a>, node: &str) -> Option<&'a str> {
    index
        .category_of
        .get(node)
        .copied()
        .or_else(|| index.categories.get(node).copied())
}

/// Whether a method's disease fact fits the answered disease node.
fn disease_fits(index: &FilterOptionsIndex<'_>, m: &Method, answer: &str) -> bool {
    match m.disease.scope {
        DiseaseScope::Any => true,
        DiseaseScope::AnySolidTumour => {
            node_category(index, answer) == Some(SOLID_TUMOUR_CATEGORY)
        }
        DiseaseScope::AnyCancer => matches!(
            node_category(index, answer),
            Some(SOLID_TUMOUR_CATEGORY) | Some(BLOOD_CANCER_CATEGORY)
        ),
        DiseaseScope::Group => {
            // A category id answer ("another <category> disease, not listed")
            // matches only the `any`/`any-…` scopes, never a group method.
            if index.categories.contains(answer) {
                return false;
            }
            m.disease.groups.iter().any(|g| {
                g == answer
                    // Answer = a disease: the method is made for one of its
                    // children.
                    || index
                        .children_of
                        .get(answer)
                        .is_some_and(|kids| kids.iter().any(|k| k == g))
                    // Answer = a child: the method is made for the parent
                    // disease. A sibling child never fits (its parent is not
                    // the method's group).
                    || index.parent_of.get(answer) == Some(&g.as_str())
            })
        }
    }
}

/// Whether a method's treatment fact fits the ticked base classes. A
/// `not-stated` method always stays; a stated/inferred method stays unless it
/// shares NO class with the ticks.
fn treatment_fits(m: &Method, ticks: &[String]) -> bool {
    match m.treatment.confidence {
        TreatmentConfidence::NotStated => true,
        TreatmentConfidence::Stated | TreatmentConfidence::Inferred => m
            .treatment
            .classes
            .iter()
            .any(|c| ticks.iter().any(|t| t == c)),
    }
}

/// Validate a filter-answers block against the catalogue's `filter_options`
/// vocabulary. An id outside it is an error, never a silent "any" — the
/// surface's 422 and the engine's failure variant share this predicate.
pub fn validate_method_filters(
    cat: &Catalogue,
    answers: &MethodFilters,
) -> Result<(), MethodFilterError> {
    validate_answers_in(cat, &filter_options_index(&cat.filter_options), answers)
}

/// [`validate_method_filters`] against an already-built [`FilterOptionsIndex`]:
/// the index is built ONCE per request (never per method — the per-method
/// filters below trust this check) and every answer is checked against it.
fn validate_answers_in(
    cat: &Catalogue,
    index: &FilterOptionsIndex<'_>,
    answers: &MethodFilters,
) -> Result<(), MethodFilterError> {
    if let Some(disease) = &answers.disease_group {
        if node_category(index, disease).is_none() {
            return Err(MethodFilterError::UnknownDiseaseGroup(disease.clone()));
        }
    }
    if let Some(classes) = &answers.treatment_classes {
        for class in classes {
            if !cat
                .filter_options
                .treatment_classes
                .iter()
                .any(|t| t.id == *class)
            {
                return Err(MethodFilterError::UnknownTreatmentClass(class.clone()));
            }
        }
    }
    Ok(())
}

/// Whether a declared output is a survival-probability column of the closed
/// vocabulary: `p_progression_H*` / `p_death_H*` (the wildcard forms) or
/// `p_progression_H<digits>` / `p_death_H<digits>` (one concrete horizon).
/// The prefix alone is not the vocabulary, and a later syllable — say a
/// made-up `p_death_Hazard` — is NOT a survival-probability output even
/// though it shares the prefix (the raw `starts_with` check would have
/// matched it).
fn is_survival_probability_output(output: &str) -> bool {
    ["p_progression_H", "p_death_H"].iter().any(|prefix| match output.strip_prefix(prefix) {
        Some("*") => true,
        Some(rest) => !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    })
}

/// Whether a method is offered under a "what to predict" choice: a method is
/// offered under a choice when its own group is that choice OR it declares an
/// output that serves the choice.
///
/// The rule table over `m.own_outputs` (the closed vocabulary
/// `risk | risk_<x> | call | p_progression_H<h> | p_death_H<h> |
/// p_no_response | p_progressive_disease`, with the catalogue's
/// `p_progression_H*` / `p_death_H*` wildcard forms):
///
/// - [`MethodGroup::ResponseProbability`]: group match OR a `p_no_response`
///   / `p_progressive_disease` output;
/// - [`MethodGroup::StaticRisk`]: group match OR any survival-probability
///   output ([`is_survival_probability_output`]) — a survival-probability
///   output is a static-risk output;
/// - [`MethodGroup::DynamicRisk`]: group match ONLY (no output tells what
///   makes a model dynamic);
/// - [`MethodGroup::ResponseCall`]: group match OR a `call` output (a
///   declared `call` is a yes/no answer about the treatment failing).
fn serves_group(m: &Method, group: MethodGroup) -> bool {
    if m.group == group {
        return true;
    }
    match group {
        MethodGroup::ResponseProbability => {
            declares(&m.own_outputs, "p_no_response")
                || declares(&m.own_outputs, "p_progressive_disease")
        }
        MethodGroup::StaticRisk => {
            m.own_outputs.iter().any(|o| is_survival_probability_output(o))
        }
        MethodGroup::DynamicRisk => false,
        MethodGroup::ResponseCall => declares(&m.own_outputs, "call"),
    }
}

/// The method-filter reasons of one method, in the fixed order disease →
/// treatment → outcome (before every marker/schedule reason), with the
/// per-code params. Empty when the answers fit or are absent. The answers
/// must be validated first ([`validate_answers_in`]) and the option index
/// built once per request ([`filter_options_index`]) — an unknown id here is
/// the engine's error, never a silent "any".
fn filter_reasons(
    index: &FilterOptionsIndex<'_>,
    m: &Method,
    answers: &MethodFilters,
) -> Vec<Reason> {
    let mut reasons: Vec<Reason> = Vec::new();
    if let Some(disease) = &answers.disease_group {
        if !disease_fits(index, m, disease) {
            let made_for = if m.disease.scope == DiseaseScope::Group {
                m.disease.groups.join(", ")
            } else {
                m.disease.scope.as_str().to_string()
            };
            reasons.push(Reason {
                code: ReasonCode::DiseaseNotMatched,
                params: BTreeMap::from([
                    ("made_for".to_string(), serde_json::Value::String(made_for)),
                    ("answer".to_string(), serde_json::Value::String(disease.clone())),
                ]),
                group_id: None,
            });
        }
    }
    if let Some(classes) = &answers.treatment_classes {
        if !classes.is_empty() && !treatment_fits(m, classes) {
            reasons.push(Reason {
                code: ReasonCode::TreatmentNotMatched,
                params: BTreeMap::from([
                    (
                        "made_for".to_string(),
                        serde_json::Value::String(m.treatment.classes.join(", ")),
                    ),
                    (
                        "answer".to_string(),
                        serde_json::Value::String(classes.join(", ")),
                    ),
                ]),
                group_id: None,
            });
        }
    }
    if let Some(group) = answers.method_group {
        if !serves_group(m, group) {
            reasons.push(Reason {
                code: ReasonCode::OutcomeNotMatched,
                params: BTreeMap::from([
                    (
                        "predicts".to_string(),
                        serde_json::Value::String(m.group.as_str().to_string()),
                    ),
                    (
                        "answer".to_string(),
                        serde_json::Value::String(group.as_str().to_string()),
                    ),
                ]),
                group_id: None,
            });
        }
    }
    reasons
}

// ─────────────────────────────────────────────────────────────────────────────
// The rule port (data.py lines 131-160, copied verbatim — the regexes are the
// contract, see DEC-5/INV-2)
// ─────────────────────────────────────────────────────────────────────────────

const LOINC_KEY_PATTERN: &str = r"(?i)\bLOINC\b";
const LOINC_CODE_PATTERN: &str = r"\b\d{2,6}-\d{1,2}\b";
const HGNC_PATTERN: &str = r"(?i)\bHGNC\b\s*:?\s*([A-Za-z0-9][A-Za-z0-9_.\-]*)";
const GENE_PATTERN: &str = r"(?i)\bgene\b\s*:?\s*([A-Z][A-Z0-9][A-Z0-9_.\-]*)";
const UNIPROT_PATTERN: &str =
    r"(?i)\bUniProt\b\s*\(?\s*([OPQ][0-9][A-Z0-9]{3}[0-9]|[A-NR-Z][0-9][A-Z][A-Z0-9]{2}[0-9][A-Z0-9]{2}[0-9])";
const UNIPROT_ACC_PATTERN: &str =
    r"\b[OPQ][0-9][A-Z0-9]{3}[0-9]\b|\b[A-NR-Z][0-9][A-Z][A-Z0-9]{2}[0-9][A-Z0-9]{2}[0-9]\b";
const HMDB_PATTERN: &str = r"(?i)\bHMDB\d{6,8}\b";
const MIRBASE_PATTERN: &str = r"(?i)\b(MIMAT\d{5,}|MI\d{7})\b";
const NO_HGNC_PATTERN: &str = r"(?i)\bno\s+HGNC\b";
const UNIPROT_ANY_PATTERN: &str = r"(?i)uniprot";
/// The clause separator of a `standard_id` text (data.py line 149).
const CLAUSE_SEPARATOR_PATTERN: &str = r"[;()\[\]{}]";

/// The `_HGNC_STOP` list — words that follow "HGNC" but are not identifiers.
const HGNC_STOP: [&str; 7] = [
    "term",
    "id",
    "identifier",
    "symbol",
    "name",
    "gene",
    "genes",
];

fn re(pattern: &'static str) -> &'static Regex {
    // The patterns are compile-time constants; a panic is a build-time bug
    // (they are validated by the unit suite on first use).
    static CACHE: OnceLock<BTreeMap<&str, Regex>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut m = BTreeMap::new();
        for p in [
            LOINC_KEY_PATTERN,
            LOINC_CODE_PATTERN,
            HGNC_PATTERN,
            GENE_PATTERN,
            UNIPROT_PATTERN,
            UNIPROT_ACC_PATTERN,
            HMDB_PATTERN,
            MIRBASE_PATTERN,
            NO_HGNC_PATTERN,
            UNIPROT_ANY_PATTERN,
            CLAUSE_SEPARATOR_PATTERN,
        ] {
            m.insert(p, Regex::new(p).expect("static pattern"));
        }
        m
    })
    .get(pattern)
    .expect("pattern is in the cache")
}

/// The standard ids in a `standard_id` text (lower-cased set) — the port of
/// data.py `parse_standard_ids`: LOINC codes, HGNC symbols/ids, UniProt
/// accessions, HMDB ids, miRBase accessions; matching is case-insensitive.
/// The returned set semantics match data.py's set exactly (EXAMPLE-E6).
pub fn parse_standard_ids(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if text.is_empty() {
        return out;
    }
    // LOINC codes of one clause travel together (dot, comma, slash); the
    // clause split is data.py's `re.split(r"[;()\[\]{}]", t)`.
    for clause in re(CLAUSE_SEPARATOR_PATTERN).split(text) {
        if re(LOINC_KEY_PATTERN).is_match(clause) {
            for m in re(LOINC_CODE_PATTERN).find_iter(clause) {
                out.insert(m.as_str().to_string());
            }
        }
    }
    let hg = re(NO_HGNC_PATTERN).replace_all(text, " no-hgnc ");
    for caps in re(HGNC_PATTERN).captures_iter(&hg) {
        let x = caps.get(1).expect("capture 1").as_str();
        if !HGNC_STOP.contains(&x.to_ascii_lowercase().as_str()) {
            out.insert(x.to_ascii_lowercase());
        }
    }
    for caps in re(GENE_PATTERN).captures_iter(text) {
        out.insert(caps.get(1).expect("capture 1").as_str().to_ascii_lowercase());
    }
    for caps in re(UNIPROT_PATTERN).captures_iter(text) {
        out.insert(caps.get(1).expect("capture 1").as_str().to_ascii_lowercase());
    }
    if re(UNIPROT_ANY_PATTERN).is_match(text) {
        for m in re(UNIPROT_ACC_PATTERN).find_iter(text) {
            out.insert(m.as_str().to_ascii_lowercase());
        }
    }
    for m in re(HMDB_PATTERN).find_iter(text) {
        out.insert(m.as_str().to_ascii_lowercase());
    }
    for caps in re(MIRBASE_PATTERN).captures_iter(text) {
        out.insert(caps.get(1).expect("capture 1").as_str().to_ascii_lowercase());
    }
    out
}

/// The ONE name/id surface of a file marker for recorded-saved-model-feature
/// matching (audit fix 2 — the engine's
/// [`model_store::eligibility::features_resolution`] and the reuse executor's
/// recorded-feature selection must resolve a recorded feature with the SAME
/// inputs, or "can run" and the run disagree): the marker's own `name` (the
/// inventory key / the bundle feature), its `display_name`, and EVERY
/// `(system, id)` entry with its vocabulary name/alias surface (the
/// `other`-system fallback names — the vocabulary is the only source of
/// names, never an app-side marker list). Both sides feed their marker's
/// facts to this ONE helper — the day a recorded display name or a secondary
/// standard id resolves at eligibility, it resolves in the run too.
pub fn marker_matching_surface(
    vocabulary: &[VocabularyMarker],
    name: &str,
    display_name: &str,
    standard_ids: &[StandardId],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut names = BTreeSet::new();
    names.insert(name.trim().to_ascii_lowercase());
    names.insert(display_name.trim().to_ascii_lowercase());
    let mut ids = BTreeSet::new();
    for sid in standard_ids {
        ids.insert(sid.id.to_ascii_lowercase());
        if let Some(v) = vocabulary.iter().find(|v| {
            v.system.as_str().eq_ignore_ascii_case(&sid.system)
                && v.id.eq_ignore_ascii_case(&sid.id)
        }) {
            names.insert(v.id.to_ascii_lowercase());
            names.insert(v.display_name.trim().to_ascii_lowercase());
            for a in &v.aliases {
                names.insert(a.trim().to_ascii_lowercase());
            }
        }
    }
    (names, ids)
}

/// The ONE recorded-saved-model-feature matcher core (audit fix 2 — the
/// engine's [`model_store::eligibility::features_resolution`] and the reuse
/// executor's recorded-feature selection must resolve a recorded feature with
/// the SAME rules, or "can run" and the run disagree): the feature text
/// resolves when it equals a name of the file marker (case-insensitive — the
/// `key`/`display_name` equality) or its parsed standard ids hit one of the
/// marker's ids, or it is one of the vocabulary name/alias surface (the
/// `other`-system fallback names). `names`/`ids` are the file marker's
/// lower-cased names and ids (see [`marker_matching_surface`] — the ONE
/// builder of that pair).
pub fn recorded_feature_matches(
    feature: &str,
    names: &BTreeSet<String>,
    ids: &BTreeSet<String>,
) -> bool {
    let f = feature.trim();
    if names.contains(&f.to_ascii_lowercase()) {
        return true;
    }
    let parsed = parse_standard_ids(f);
    if parsed.is_empty() {
        return false;
    }
    parsed.iter().any(|p| ids.contains(&p.to_ascii_lowercase()))
}

/// The port of data.py `is_companion`: a `__detected`/`__lod` column travels
/// with its marker and never ranks or matches.
pub fn is_companion(name: &str) -> bool {
    name.ends_with("__detected") || name.ends_with("__lod")
}

/// One mapping-row-shaped input of the port (data.py's row dict): the fields
/// `required_marker_match` reads. `dataset_features` are the row's feature
/// list (already normalized by the caller — the reference's `_strlist`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitMarkerRow {
    pub marker: String,
    pub standard_id: String,
    pub dataset_features: Vec<String>,
    pub status: String,
}

/// The port's result shape (data.py's return dict of `required_marker_match`):
/// `features` = the dataset features of the matched rows that are in the
/// unit; `reason` = `None` when ok, else the reference's reason string.
#[derive(Debug, Clone)]
pub struct RequiredMarkerMatch {
    pub ok: bool,
    pub matched_ids: Vec<String>,
    pub missing_ids: Vec<String>,
    pub features: Vec<String>,
    pub fraction: f64,
    pub reason: Option<String>,
    pub required: Option<RequiredMarkers>,
}

impl RequiredMarkerMatch {
    /// The reference's result for an empty required list (the port's shape).
    pub fn not_measured(required: &RequiredMarkers) -> Self {
        Self {
            ok: false,
            matched_ids: Vec::new(),
            missing_ids: Vec::new(),
            features: Vec::new(),
            fraction: 0.0,
            reason: Some(REQUIRED_MARKERS_NOT_MEASURED.to_string()),
            required: Some(required.clone()),
        }
    }
}

/// The port of data.py `required_marker_match`: match a method's required
/// markers against the rows of one unit. Only rows whose first status word is
/// `mapped`/`partly` and whose features intersect the unit's candidate
/// `features` belong to the unit; a required id is present when a row's
/// `standard_id` parses to it (case-insensitive), and for the `other` system
/// the row's marker/feature names also count (when no standard id parses).
pub fn required_marker_match(
    rows: &[UnitMarkerRow],
    features: &[String],
    required: &RequiredMarkers,
) -> RequiredMarkerMatch {
    let req: Vec<(String, String)> = required
        .markers
        .iter()
        .filter(|m| !m.id.is_empty())
        .map(|m| (m.id_system.to_ascii_lowercase(), m.id.trim().to_ascii_lowercase()))
        .collect();
    let match_all = matches!(required.match_mode, MatchMode::All);
    let frac = required.min_fraction.max(0.0);
    if req.is_empty() {
        return RequiredMarkerMatch::not_measured(required);
    }
    let feats: Vec<String> = features.to_vec();
    let mut unit_rows: Vec<(&UnitMarkerRow, Vec<String>)> = Vec::new();
    for r in rows {
        let status = r.status.split(' ').next().unwrap_or("");
        if status != "mapped" && status != "partly" {
            continue;
        }
        let rf: Vec<String> = r
            .dataset_features
            .iter()
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .collect();
        if !rf.is_empty() && !feats.is_empty() && !rf.iter().any(|f| feats.contains(f)) {
            continue; // a row of another modality of the dataset
        }
        unit_rows.push((r, rf));
    }
    let mut hit: Vec<Vec<(&UnitMarkerRow, Vec<String>)>> = vec![Vec::new(); req.len()];
    for (r, rf) in &unit_rows {
        let ids = parse_standard_ids(&r.standard_id);
        let mut names = BTreeSet::new();
        names.insert(r.marker.trim().to_ascii_lowercase());
        for f in rf {
            names.insert(f.to_ascii_lowercase());
        }
        for (i, (system, rid)) in req.iter().enumerate() {
            if ids.contains(rid) || (system == "other" && names.contains(rid) && !ids.contains(rid))
            {
                hit[i].push((r, rf.clone()));
            }
        }
    }
    let present: Vec<usize> = (0..req.len()).filter(|i| !hit[*i].is_empty()).collect();
    let fraction = present.len() as f64 / req.len() as f64;
    let ok = fraction >= if match_all { 1.0 } else { frac - 1e-9 };
    let mut got: Vec<String> = Vec::new();
    for i in &present {
        for (_r, rf) in &hit[*i] {
            for f in rf {
                if feats.is_empty() || feats.contains(f) {
                    got.push(f.clone());
                }
            }
        }
    }
    let features: Vec<String> = got.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
    RequiredMarkerMatch {
        ok,
        matched_ids: present.iter().map(|i| req[*i].1.clone()).collect(),
        missing_ids: (0..req.len())
            .filter(|i| !present.contains(i))
            .map(|i| req[i].1.clone())
            .collect(),
        features,
        fraction,
        reason: if ok { None } else { Some(REQUIRED_MARKERS_NOT_MEASURED.to_string()) },
        required: Some(required.clone()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The estimate helper (DEC-7; the eligibility response carries the per-method
// seconds, and ITEM-4's estimates endpoint is built on the same shape)
// ─────────────────────────────────────────────────────────────────────────────

/// The per-method estimate seconds (DEC-7): `base_seconds_per_fold ×
/// (patients / REFERENCE_PATIENTS) × (REFERENCE_CPUS / cpus)`.
pub fn estimate_seconds_for(method: &Method, patients: u32, cpus: u32) -> f64 {
    let cpus = if cpus == 0 { DEFAULT_ESTIMATE_CPUS } else { cpus };
    method.timing.base_seconds_per_fold
        * (patients as f64 / REFERENCE_PATIENTS as f64)
        * (REFERENCE_CPUS as f64 / cpus as f64)
}

/// The per-method estimate quality — the timing fact's quality, verbatim.
pub fn estimate_quality_for(method: &Method) -> TimingQuality {
    method.timing.quality
}

// ─────────────────────────────────────────────────────────────────────────────
// The eligibility engine (pure; no I/O) + the runtime-env stage
// ─────────────────────────────────────────────────────────────────────────────

/// Whether `method_id` has a published environment for THIS computer — the
/// host-arch entry of the images list (`images`, the `images` half of the
/// same method list the catalogue came from). This is the ONE runtime-env
/// predicate: the eligibility stage below and the engine's run-start
/// classification ([`execution_engine::orchestrator::classify`]) look at the
/// same list entry, so a method the screens mark cannot-run is exactly a
/// method the engine will not start, and vice versa.
///
/// Module note: `method_catalogue` is a provider of the execution engine, and
/// this predicate reads the engine module's images type (the same crate, no
/// runtime init order dependency). Every runtime-stage entry point takes the
/// images list next to the catalogue, so a consumer cannot forget the runtime
/// check (the original CM-1 defect was exactly a consumer that only ever saw
/// marker verdicts) and the two halves always come from one list snapshot.
pub fn runtime_env_available(images: &EnvManifest, method_id: &str) -> bool {
    EnvArch::host().is_some_and(|arch| images.find(method_id, arch).is_some())
}

/// Run eligibility over one method list (PROV-MC-7's in-process seam; the
/// run's classification passes the run's own snapshot): the pure verdicts +
/// the runtime stages ([`runtime_stages`]), naming the list it answered from
/// (`method_list_sequence`) exactly as the HTTP surface does.
///
/// The seam is TOTAL and never applies method filters: its production caller
/// ([`execution_engine::orchestrator`]'s run-start classification) posts the
/// run's own inventory, which carries no method filters — the answers choose
/// which methods are OFFERED on the screens, not what a run can compute. To
/// make that explicit, any method filters in the request are ignored (the
/// inventory's `filters` block / the preview's three fields are cleared on a
/// copy before computing), so an unknown method filter cannot reach the engine
/// here and the call cannot fail. The HTTP surface's seat
/// ([`eligibility_calibrated`]) is the variant that returns
/// [`MethodFilterError`] for the 422.
pub fn eligibility(list: &MethodList, req: &EligibilityRequest) -> EligibilityResponse {
    eligibility_with_runner(
        list,
        req,
        crate::modules::sandbox::config::methods_cannot_run_here().as_deref(),
    )
}

/// [`eligibility`] with the runner sentence INJECTED — the testable variant
/// the engine's run-start classification uses (its `classify` reads
/// `crate::modules::sandbox::config::methods_cannot_run_here` ONCE and
/// passes the SAME sentence to the eligibility stage and the run-row detail,
/// so the screens, the row and the plan can never disagree). `why` is the
/// probe's sentence or `None` (sandbox ready, or not booted yet): `None` is
/// byte-identical to the real value on Linux/macOS and pre-boot windows, so
/// unit tests can drive both shapes without ever setting the process-wide
/// boot flags.
pub fn eligibility_with_runner(
    list: &MethodList,
    req: &EligibilityRequest,
    why: Option<&str>,
) -> EligibilityResponse {
    let mut response = runtime_stages_with(
        &list.images,
        eligibility_ignoring_filters(&list.catalogue, req),
        why,
    );
    response.method_list_sequence = Some(list.sequence);
    response
}

/// [`eligibility`] with the app's measured-time calibration — the HTTP
/// surface's seat (`POST /api/methods/eligibility`): the same engine as the
/// in-process seam, so their answers never drift (TEST-MC-31 compares them on
/// the no-filters input the run posts), plus the filter-answer validation that
/// feeds the route's 422 ([`MethodFilterError`]).
pub fn eligibility_calibrated(
    list: &MethodList,
    req: &EligibilityRequest,
    calibration: &calibration::TimingCalibration,
) -> Result<EligibilityResponse, MethodFilterError> {
    let mut response =
        eligibility_for_runtime_calibrated(&list.catalogue, &list.images, req, calibration)?;
    response.method_list_sequence = Some(list.sequence);
    Ok(response)
}

/// Run eligibility over a given catalogue — the PURE engine (no runtime-env
/// stage; the test seam: handcrafted catalogues can exercise every rule,
/// including a retired method, which gets no verdict). Production consumers call [`eligibility`] or
/// [`eligibility_for_runtime`], never this directly.
pub fn eligibility_for(
    cat: &Catalogue,
    req: &EligibilityRequest,
) -> Result<EligibilityResponse, MethodFilterError> {
    eligibility_for_calibrated(cat, req, &calibration::TimingCalibration::empty())
}

/// The PURE engine with the app's measured-time calibration applied
/// (qa-fixes2 ITEM-6, R2-3): the E-screen rows' `estimated_seconds` come
/// from the calibrated reference base ([`calibration::calibrated_estimate_seconds_for`])
/// — the same seconds the estimate endpoint and the run's own estimate use,
/// so the row times, the bottom bar and the running header can never drift
/// apart. An empty calibration is byte-identical to [`eligibility_for`].
pub fn eligibility_for_calibrated(
    cat: &Catalogue,
    req: &EligibilityRequest,
    calibration: &calibration::TimingCalibration,
) -> Result<EligibilityResponse, MethodFilterError> {
    // The method filters were part of the request body: validate them ONCE per
    // request (never once per method — the per-method filters below trust
    // this check) and build the option index once with them.
    let index = filter_options_index(&cat.filter_options);
    match req {
        EligibilityRequest::Preview { preview } => {
            validate_answers_in(cat, &index, &preview.filters)?;
        }
        EligibilityRequest::Inventory { inventory } => {
            if let Some(filter) = &inventory.filters {
                validate_answers_in(cat, &index, filter)?;
            }
        }
    }
    Ok(pure_verdicts(cat, req, calibration, &index))
}

/// The pure verdicts of a request whose method filters are already validated
/// (or absent) against the catalogue's prebuilt option index — no error path.
/// [`eligibility_for_calibrated`] is the validating entry point; the
/// in-process consumers use [`eligibility_ignoring_filters`].
fn pure_verdicts(
    cat: &Catalogue,
    req: &EligibilityRequest,
    calibration: &calibration::TimingCalibration,
    index: &FilterOptionsIndex<'_>,
) -> EligibilityResponse {
    match req {
        EligibilityRequest::Preview { preview } => preview_eligibility(cat, preview, index),
        EligibilityRequest::Inventory { inventory } => {
            inventory_eligibility(cat, inventory, calibration, index)
        }
    }
}

/// [`eligibility_for`]'s TOTAL variant for the in-process consumers: any
/// method filters in `req` are IGNORED (cleared on a copy first), so the call
/// cannot fail — the answers only choose which methods are OFFERED on the
/// screens, they never gate an in-process consumer's verdicts (the example
/// picker, the run's classification; the pure engine, no runtime-env stage).
/// The HTTP surface's seat stays [`eligibility_for`] /
/// [`eligibility_calibrated`] (the variant that returns [`MethodFilterError`]
/// for the 422).
pub fn eligibility_ignoring_filters(
    cat: &Catalogue,
    req: &EligibilityRequest,
) -> EligibilityResponse {
    let cleared = clear_method_filters(req);
    pure_verdicts(
        cat,
        &cleared,
        &calibration::TimingCalibration::empty(),
        &filter_options_index(&cat.filter_options),
    )
}

/// The request with its method filters removed (the inventory's `filters` block
/// / the preview's three flattened fields) — the in-process seams' copy, so
/// the answers never reach the engine there.
fn clear_method_filters(req: &EligibilityRequest) -> EligibilityRequest {
    match req {
        EligibilityRequest::Preview { preview } => {
            let mut p = preview.clone();
            p.filters = MethodFilters::default();
            EligibilityRequest::Preview { preview: p }
        }
        EligibilityRequest::Inventory { inventory } => {
            let mut i = inventory.clone();
            i.filters = None;
            EligibilityRequest::Inventory { inventory: i }
        }
    }
}

/// The pure verdicts plus the runtime stages — the HTTP surface's seat
/// (the engine's in-process seam is [`eligibility`], the same two steps).
pub fn eligibility_for_runtime(
    cat: &Catalogue,
    images: &EnvManifest,
    req: &EligibilityRequest,
) -> Result<EligibilityResponse, MethodFilterError> {
    eligibility_for_runtime_calibrated(cat, images, req, &calibration::TimingCalibration::empty())
}

/// The runtime stages with the calibration applied (the eligibility route's
/// seat: the handler loads the calibration snapshot and passes it in — the
/// engine itself stays DB-free).
pub fn eligibility_for_runtime_calibrated(
    cat: &Catalogue,
    images: &EnvManifest,
    req: &EligibilityRequest,
    calibration: &calibration::TimingCalibration,
) -> Result<EligibilityResponse, MethodFilterError> {
    Ok(runtime_stages(
        images,
        eligibility_for_calibrated(cat, req, calibration)?,
    ))
}

/// The RUNTIME stages over the pure verdicts, in the ONE place both
/// production entry points use (so the HTTP seat and the in-process run-start
/// seam cannot drift — TEST-MC-31 compares them field by field):
/// [`with_runtime_env`] first, then [`with_runner`].
fn runtime_stages(images: &EnvManifest, resp: EligibilityResponse) -> EligibilityResponse {
    runtime_stages_with(
        images,
        resp,
        crate::modules::sandbox::config::methods_cannot_run_here().as_deref(),
    )
}

/// [`runtime_stages`] with the runner sentence INJECTED — the testable seam
/// (its `Some`/`None` never touch the process-wide boot flags): the env stage
/// first, the runner stage second, exactly the production order.
fn runtime_stages_with(
    images: &EnvManifest,
    resp: EligibilityResponse,
    why: Option<&str>,
) -> EligibilityResponse {
    let resp = with_runtime_env(images, resp);
    with_runner(resp, why)
}

/// The RUNTIME-ENV stage (CM-1's fix): a catalogue method with no published
/// environment can never start (the engine's run-start
/// `ENV_UNKNOWN`), so every such verdict is reclassified to `cannot_run` with
/// [`ReasonCode::EnvImageMissing`] pushed FIRST (the first reason is the row's
/// one detail line + the engine's run-row reason), the totals are recomputed,
/// and `total_no_env` counts them (the catalogue still lists them; the count
/// is the "N are not installed" fact the list header needs).
fn with_runtime_env(images: &EnvManifest, mut resp: EligibilityResponse) -> EligibilityResponse {
    for m in &mut resp.methods {
        if runtime_env_available(images, &m.id) {
            continue;
        }
        m.status = EligibilityStatus::CannotRun;
        m.reasons.insert(
            0,
            Reason {
                code: ReasonCode::EnvImageMissing,
                params: BTreeMap::new(),
                group_id: None,
            },
        );
    }
    let total_fit = resp
        .methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CanRun)
        .count() as u32;
    let total_some = resp
        .methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CanRunSome)
        .count() as u32;
    let total_cannot = resp
        .methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CannotRun)
        .count() as u32;
    let total_no_env = resp
        .methods
        .iter()
        .filter(|m| m.reasons.iter().any(|r| r.code == ReasonCode::EnvImageMissing))
        .count() as u32;
    EligibilityResponse {
        methods: resp.methods,
        total_fit,
        total_some,
        total_cannot,
        total_no_env,
        method_list_sequence: resp.method_list_sequence,
    }
}

/// The RUNNER stage: when no method can run at all — on Windows: WSL 2
/// missing, too old or turned off, the app's WSL runtime missing
/// (`RootfsUnavailable`), or the app's run folder not creatable
/// (`WorkspaceInitFailed`); `why` is the boot-probe sentence. No method can
/// be offered: every verdict is reclassified to `cannot_run` with
/// [`ReasonCode::RunnerUnavailable`] pushed FIRST (a method
/// with no published environment keeps [`ReasonCode::EnvImageMissing`] BEHIND
/// it — the runner fact is the one that matters now), the totals are
/// recomputed, and `total_no_env` counts the methods with either code, each
/// method once. `None` (sandbox ready, or not booted yet) returns the
/// response UNCHANGED.
fn with_runner(mut resp: EligibilityResponse, why: Option<&str>) -> EligibilityResponse {
    if why.is_none() {
        return resp;
    }
    for m in &mut resp.methods {
        m.status = EligibilityStatus::CannotRun;
        m.reasons.insert(
            0,
            Reason {
                code: ReasonCode::RunnerUnavailable,
                params: BTreeMap::new(),
                group_id: None,
            },
        );
    }
    let total_fit = resp
        .methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CanRun)
        .count() as u32;
    let total_some = resp
        .methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CanRunSome)
        .count() as u32;
    let total_cannot = resp
        .methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CannotRun)
        .count() as u32;
    let total_no_env = resp
        .methods
        .iter()
        .filter(|m| {
            m.reasons.iter().any(|r| {
                r.code == ReasonCode::EnvImageMissing || r.code == ReasonCode::RunnerUnavailable
            })
        })
        .count() as u32;
    EligibilityResponse {
        methods: resp.methods,
        total_fit,
        total_some,
        total_cannot,
        total_no_env,
        method_list_sequence: resp.method_list_sequence,
    }
}

/// Screen B's request (the PREVIEW body): the panel is answered from the
/// schedule + marker-group + method filters, without any patient data.
///
/// The caller ([`eligibility_for_calibrated`]) has already validated the
/// method filters against the catalogue once per request and built the option
/// index (`index`) — an id outside the catalogue is the surface's 422 (the
/// entry point's error), never a silent widening here.
fn preview_eligibility(
    cat: &Catalogue,
    req: &PreviewEligibilityRequest,
    index: &FilterOptionsIndex<'_>,
) -> EligibilityResponse {
    // R3-intake-2: an unanswered schedule question counts as "any" — the
    // panel never excludes a method on an axis the user did not answer (the
    // old client sent the board's first options when unanswered, so an
    // untouched question narrowed the fit count as if it were answered).
    // The minimum-draws verdict is applied only when the on-treatment draw
    // count is known; an answered "always" before-treatment question adds
    // the baseline draw to that schedule (an unanswered one can be either,
    // so it adds nothing — and never produces a can_run_some reclassification).
    // The method filters follow the same rule on their axes (absent = any),
    // but an id outside the catalogue remains an ERROR (the surface's 422,
    // asserted by the entry point once per request), never a silent widening.
    let scheduled = req
        .draws_during_treatment
        .map(|draws| draws + if req.before_treatment.as_deref() == Some("always") { 1 } else { 0 });
    let mut methods = Vec::with_capacity(cat.methods.len());
    // A retired method (`runnable: false`) is not offered: it gets no verdict.
    for m in cat.methods.iter().filter(|m| m.runnable) {
        // The filter-answer reasons come FIRST (disease, treatment, outcome —
        // before the marker-group and draw reasons); `filters_ok` is captured
        // before the marker reasons are pushed onto the same list.
        let mut reasons = filter_reasons(index, m, &req.filters);
        let filters_ok = reasons.is_empty();
        let mut missing_groups: Vec<MissingGroup> = Vec::new();
        for gid in &m.marker_groups_required {
            if !req.marker_groups.get(gid).copied().unwrap_or(false) {
                let label = cat
                    .group(gid)
                    .map(|g| g.display_name.clone())
                    .unwrap_or_else(|| gid.clone());
                missing_groups.push(MissingGroup {
                    group_id: gid.clone(),
                    display_name: label,
                });
                reasons.push(Reason {
                    code: ReasonCode::MarkerGroupMissing,
                    params: BTreeMap::from([(
                        "group_id".to_string(),
                        serde_json::Value::String(gid.clone()),
                    )]),
                    group_id: Some(gid.clone()),
                });
            }
        }
        let schedule_ok = match scheduled {
            None => true,
            Some(s) => m.min_draws <= s,
        };
        if !schedule_ok {
            reasons.push(Reason {
                code: ReasonCode::MinDrawsUnmet,
                params: BTreeMap::from([
                    ("required".to_string(), serde_json::Value::from(m.min_draws)),
                    ("planned".to_string(), serde_json::Value::from(scheduled.unwrap_or(0))),
                ]),
                group_id: None,
            });
        }
        // The schedule's patient split: a "sometimes" before-treatment answer
        // means some patients have no baseline draw.
        let some_baseline = m.needs_baseline && req.before_treatment.as_deref() == Some("sometimes");
        // The file-inventory marker verdicts (single-marker-choice round 1b):
        // with the inventory block (the plan's markers for a no-list method),
        // the preview's marker verdicts are the inventory path's — count /
        // required-marker presence / plan refusal, no draw coverage. Without
        // it, exactly today. Every marker reason here is a hard refusal.
        let (marker_reasons, marker_missing) = preview_marker_verdicts(
            cat,
            req.inventory.as_ref(),
            req.marker_plan
                .as_ref()
                .or_else(|| req.inventory.as_ref().and_then(|i| i.marker_plan.as_ref())),
            m,
        );
        let marker_failed = !marker_reasons.is_empty();
        reasons.extend(marker_reasons);
        let status = if marker_failed || !missing_groups.is_empty() || !schedule_ok || !filters_ok {
            EligibilityStatus::CannotRun
        } else if some_baseline {
            EligibilityStatus::CanRunSome
        } else {
            EligibilityStatus::CanRun
        };
        methods.push(MethodEligibility {
            id: m.id.clone(),
            status,
            reasons,
            missing_markers: marker_missing,
            missing_groups,
            coverage: Coverage {
                eligible: if schedule_ok { 1 } else { 0 },
                total: 1,
                fraction: if schedule_ok { 1.0 } else { 0.0 },
            },
            min_draws: MinDraws {
                required: m.min_draws,
                met: if schedule_ok { 1 } else { 0 },
                unmet_patients: 0,
            },
            // No patients at screen B: the estimate is the raw reference
            // cohort value scaled to zero patients (0 — the B panel does not
            // promise a time yet; the E-screen inventory carries the count).
            estimated_seconds: estimate_seconds_for(m, 0, DEFAULT_ESTIMATE_CPUS),
            estimate_quality: estimate_quality_for(m),
        });
    }
    finish(methods)
}

/// The inventory path (screens C/N/E — the consumer that holds the file posts
/// the validated inventory), with the measured-time calibration applied to
/// the rows' `estimated_seconds`/`estimate_quality`. When the request carries
/// the `filters` answers, the method filters run on the verdicts too (the same
/// three hard reasons, pushed before every marker/draw reason).
///
/// The caller ([`eligibility_for_calibrated`]) has already validated the
/// `filters` answers (when present) once per request and built the option index
/// (`index`) — the per-method loop below never validates or indexes again; a
/// retired method is never offered, with or without answers.
fn inventory_eligibility(
    cat: &Catalogue,
    inv: &InventoryEligibilityRequest,
    calibration: &calibration::TimingCalibration,
    index: &FilterOptionsIndex<'_>,
) -> EligibilityResponse {
    let mut methods = Vec::with_capacity(cat.methods.len());
    // A retired method (`runnable: false`) is not offered: it gets no verdict.
    for m in cat.methods.iter().filter(|m| m.runnable) {
        methods.push(inventory_method(cat, inv, m, calibration, index));
    }
    finish(methods)
}

fn finish(methods: Vec<MethodEligibility>) -> EligibilityResponse {
    let total_fit = methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CanRun)
        .count() as u32;
    let total_some = methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CanRunSome)
        .count() as u32;
    let total_cannot = methods
        .iter()
        .filter(|m| m.status == EligibilityStatus::CannotRun)
        .count() as u32;
    EligibilityResponse {
        methods,
        total_fit,
        total_some,
        total_cannot,
        // The pure core carries no env facts; the runtime-env stage
        // (with_runtime_env) fills the count.
        total_no_env: 0,
        // The route names the list it answered from.
        method_list_sequence: None,
    }
}

/// One method verdict for an inventory request. The `filters` answers were
/// already validated by the caller ([`eligibility_for_calibrated`]) and
/// `index` is the one option index built per request — this function has no
/// error path.
fn inventory_method(
    cat: &Catalogue,
    inv: &InventoryEligibilityRequest,
    m: &Method,
    calibration: &calibration::TimingCalibration,
    index: &FilterOptionsIndex<'_>,
) -> MethodEligibility {
    // The filter-answer reasons come FIRST (disease, treatment, outcome —
    // before every marker/draw reason); absent answers add nothing.
    let mut reasons = match &inv.filters {
        Some(filter) => filter_reasons(index, m, filter),
        None => Vec::new(),
    };
    let mut missing_markers: Vec<MissingMarker> = Vec::new();

    // Outcome availability (the reconcile-grown codes; the request carries
    // them when the consumer knows the file's outcome columns).
    if let Some(outcomes) = &inv.outcomes {
        outcome_reasons(m, outcomes, &mut reasons);
    }

    // Required markers: the engine resolves the method's fixed marker list
    // against the file's RESOLVED inventory (parsed standard ids), applying
    // data.py's matching rules — case-insensitive (system, id) equality plus
    // the `other`-system name/alias fallback (the vocabulary resolution gives
    // the names set; the join offer's alias surface counts).
    let resolved = if let Some(req) = &m.required_markers {
        let (req_reasons, req_missing, used) = required_marker_verdict(cat, inv, req);
        reasons.extend(req_reasons);
        missing_markers = req_missing;
        used
    } else {
        // No fixed marker list: the method consumes markers of the file (any /
        // single / multi kind); every measure column is a candidate —
        // detection-call columns are a signal, not a value.
        inv.markers
            .iter()
            .filter(|mk| !mk.is_detection_call)
            .collect::<Vec<_>>()
    };
    // The marker plan (single-marker-choice round 1b): a no-list method is
    // evaluated on its PLANNED markers (the same markers_for + choice rule as
    // the run engine), and the plan's refusals are the verdict's reasons — a
    // refused method is never ALSO counted/draw-scored (`refused`).
    let (resolved, refused) = if m.required_markers.is_none() {
        match planned_resolution(inv, m.markers.kind, m.markers.count) {
            Some((used, plan_reasons)) => {
                let refused = !plan_reasons.is_empty();
                reasons.extend(plan_reasons);
                (used, refused)
            }
            None => (resolved, false),
        }
    } else {
        (resolved, false)
    };

    // Detection call: a method that consumes the detectability call needs a
    // detection-call marker or a marker with a __detected/__lod companion in
    // the file.
    if m.needs_detection_call
        && !inv
            .markers
            .iter()
            .any(|mk| mk.is_detection_call || mk.has_detection_companion)
    {
        reasons.push(Reason {
            code: ReasonCode::DetectionCallMissing,
            params: BTreeMap::new(),
            group_id: None,
        });
    }

    // Covariate requirement — the method facts carry the mode, not names (see
    // the module doc): the required-covariate condition is unmet exactly when
    // the file posts no covariate block at all.
    if matches!(m.covariates, CovariateMode::Required) && inv.covariates.is_empty() {
        reasons.push(Reason {
            code: ReasonCode::CovariateRequiredUnmet,
            params: BTreeMap::new(),
            group_id: None,
        });
    }

    // Unit-family compatibility: a present required marker must be measured in
    // the vocabulary's family (a percent CEA never satisfies a
    // concentration-family method; an unknown family on either side is not a
    // mismatch, and `other`-system markers have no canonical family).
    if let Some(r) = &m.required_markers {
        for mk in &resolved {
            for rm in &r.markers {
                if rm.id_system.eq_ignore_ascii_case("other") {
                    continue;
                }
                if !mk.standard_ids.iter().any(|sid| {
                    sid.system.eq_ignore_ascii_case(&rm.id_system) && sid.id.eq_ignore_ascii_case(&rm.id)
                }) {
                    continue;
                }
                if let Some(vocab) = cat.markers.iter().find(|v| {
                    v.system.as_str().eq_ignore_ascii_case(&rm.id_system)
                        && v.id.eq_ignore_ascii_case(&rm.id)
                }) {
                    if vocab.unit_family != UnitFamily::None
                        && mk.unit_family != UnitFamily::None
                        && vocab.unit_family != mk.unit_family
                    {
                        reasons.push(Reason {
                            code: ReasonCode::UnitMismatch,
                            params: BTreeMap::from([
                                ("marker".to_string(), serde_json::Value::String(vocab.id.clone())),
                                (
                                    "method_family".to_string(),
                                    serde_json::Value::String(format!("{:?}", vocab.unit_family)),
                                ),
                                (
                                    "file_family".to_string(),
                                    serde_json::Value::String(format!("{:?}", mk.unit_family)),
                                ),
                            ]),
                            group_id: None,
                        });
                    }
                }
            }
        }
    }

    // Marker count (contract 2.0's count rule): the run engine gives a method
    // that takes an exact number of markers the file's main markers (no fixed
    // list) or the file markers its fixed list resolves to, and refuses any
    // other number (`bundle::method_marker_set`, BUNDLE_MARKER_COUNT_UNMET). The
    // verdict applies the same rule, so such a method is hidden instead of being
    // offered and then failing (FOLLOW-UP 1, decided: hide it). A fixed list
    // that already misses a marker is reported as REQUIRED_MARKER_MISSING only.
    // With the marker plan, a no-list method's count is over its PLANNED
    // markers; a plan-refused method is never counted (the refusal stands).
    let list_missing = reasons.iter().any(|r| r.code == ReasonCode::RequiredMarkerMissing);
    if !refused && !list_missing {
        if let Some(reason) = if m.required_markers.is_none() && inv.marker_plan.is_some() {
            marker_count_unmet_for_candidates(m.markers.kind, m.markers.count, &resolved)
                .map(|(expected, given)| Reason {
                    code: ReasonCode::MarkerCountUnmet,
                    params: marker_count_params(expected, &given, file_main_marker_count(inv)),
                    group_id: None,
                })
        } else {
            marker_count_reason(m, inv, &resolved)
        } {
            reasons.push(reason);
        }
    }

    // Coverage (draw rule) over the method's markers (the planned ones under
    // the plan — a refused method keeps the empty verdict, the refusal is the
    // row's only marker fact).
    let (coverage, min_draws, no_value) = if refused {
        (
            Coverage {
                eligible: 0,
                total: inv.patients,
                fraction: 0.0,
            },
            MinDraws {
                required: m.min_draws,
                met: 0,
                unmet_patients: inv.patients,
            },
            0,
        )
    } else {
        draw_coverage(inv, m, &resolved)
    };
    if no_value > 0 {
        reasons.push(Reason {
            code: ReasonCode::DecisionDayUnmet,
            params: BTreeMap::from([("patients".to_string(), serde_json::Value::from(no_value))]),
            group_id: None,
        });
    }
    if min_draws.unmet_patients > 0 {
        reasons.push(Reason {
            code: ReasonCode::MinDrawsUnmet,
            params: BTreeMap::from([
                ("required".to_string(), serde_json::Value::from(min_draws.required)),
                ("met".to_string(), serde_json::Value::from(min_draws.met)),
                (
                    "unmet_patients".to_string(),
                    serde_json::Value::from(min_draws.unmet_patients),
                ),
            ]),
            group_id: None,
        });
    }

    let status = verdict(&reasons, coverage.eligible, coverage.total);
    MethodEligibility {
        id: m.id.clone(),
        status,
        reasons,
        missing_markers,
        missing_groups: Vec::new(),
        coverage,
        min_draws,
        // The row's time is the run's time: the same effective CPU count the
        // run will use (Auto = the host's detected CPUs — CM-7's one source;
        // the estimate endpoint's omission path resolves the same count) and
        // the app's measured-time calibration (R2-3 — a method the app has
        // already run estimates with its own measured per-fold seconds). The
        // request's `mode` is threaded through too (crosschecked-chances):
        // a learning run's row for a method that learns AND returns its own
        // chance carries the cross-check time factor (a fitted score-only or
        // fixed-rule method keeps today's number), so the "Fast only" preset
        // and the row's time read ONE number — the estimate engine never
        // duplicates the multiplication in the UI.
        estimated_seconds: calibration::calibrated_estimate_seconds_for_mode(
            m,
            inv.patients,
            host_cpus(),
            calibration,
            inv.mode,
        ),
        estimate_quality: calibration::calibrated_estimate_quality_for_mode(
            m,
            calibration,
            inv.mode,
        ),
    }
}

/// The engine's marker-count rule over the file inventory (the eligibility
/// mirror of `execution_engine::bundle::method_marker_set`, shared by the
/// method, saved-model and ready-made model verdicts, which all run through
/// that rule): the markers a method or model would be given are the file's
/// main markers when it has no fixed list, or the distinct file markers its
/// fixed list resolved to (`used`); a `__detected`/`__lod` companion is never a
/// main marker (`is_companion`, the engine's own predicate). Returns the
/// expected count and the markers it would be given when they differ; `None`
/// when the count fits or the kind takes any number of markers.
pub(crate) fn marker_count_unmet<'a>(
    kind: MarkerKind,
    count: u32,
    has_fixed_list: bool,
    used: &[&'a InventoryMarker],
    inv: &'a InventoryEligibilityRequest,
) -> Option<(usize, Vec<&'a InventoryMarker>)> {
    let candidates: Vec<&'a InventoryMarker> = if has_fixed_list {
        used.to_vec()
    } else {
        inv.markers.iter().collect()
    };
    marker_count_unmet_for_candidates(kind, count, &candidates)
}

/// The count rule over an explicit candidate set ([`marker_count_unmet`]'s
/// core — the marker-plan path passes the PLANNED markers, the same rule,
/// no duplicate).
fn marker_count_unmet_for_candidates<'a>(
    kind: MarkerKind,
    count: u32,
    candidates: &[&'a InventoryMarker],
) -> Option<(usize, Vec<&'a InventoryMarker>)> {
    let expected = match kind {
        MarkerKind::Single => 1usize,
        MarkerKind::Multi | MarkerKind::Panel => count as usize,
        MarkerKind::Any => return None,
    };
    let mut given: Vec<&'a InventoryMarker> = Vec::new();
    for mk in candidates {
        if is_companion(&mk.key) || given.iter().any(|g| g.key == mk.key) {
            continue;
        }
        given.push(mk);
    }
    if given.len() == expected {
        return None;
    }
    given.sort_by(|a, b| a.key.cmp(&b.key));
    Some((expected, given))
}

/// The marker-plan verdict for a NO-LIST method over the inventory
/// (single-marker-choice round 1b — the shared [`marker_rank::plan_markers`]
/// rule): `Some((planned markers, refusal reasons))` when the request carries
/// a plan; `None` without one, for a fixed-list method, or for `panel`
/// (audit fix 5 — panel keeps today's rule, with or without a list). A
/// refusal's reason(s) replace the marker-count/draw verdicts — a no-list
/// method is never counted under a plan that refuses it, and never receives
/// a marker the file lacks.
fn planned_resolution<'a>(
    inv: &'a InventoryEligibilityRequest,
    kind: MarkerKind,
    count: u32,
) -> Option<(Vec<&'a InventoryMarker>, Vec<Reason>)> {
    // Audit fix 5: only the no-list kinds are plan-evaluated; `panel` (with
    // or without a fixed list) keeps today's count rule.
    if !crate::modules::execution_engine::marker_rank::is_no_list(kind, None) {
        return None;
    }
    let block = inv.marker_plan.as_ref()?;
    // The file's main marker names, deduplicated (a marker the inventory
    // carries twice is ONE main marker — the same rule the engine applies in
    // `marker_rank::main_markers`, the reason `file_main_marker_count` exists;
    // audit fix: this list feeds `in_marker_question`'s count, so a duplicate
    // must never inflate it).
    let mut mains: Vec<String> = inv
        .markers
        .iter()
        .map(|mk| mk.key.clone())
        .filter(|key| !is_companion(key))
        .collect();
    mains.sort();
    mains.dedup();
    // Step 3's mode-only plan (the block carries NO ranking facts — the
    // `top`/`offered`/`error` are step 4's, the ranking route's answer; the
    // UI's `step3MarkerPlan` sends mode + marker only): `LeaveOut` refuses
    // the methods the question names (`in_marker_question`) and EVERY other
    // no-list method keeps the no-plan verdicts — an exactly-k / any method
    // is not in the question, it fits with the file's own markers at step 3
    // and the ranking fills the order in at step 4. `Chosen` gets its
    // step-3 planned set computed here too (there is no ranking yet to fill
    // the order in): a chosen marker the file lacks is today's
    // `MARKER_NOT_IN_FILE` refusal, and a marker in the file plans the
    // chosen marker first, then the file's OTHER main markers (in `mains`
    // order — deduplicated, companions excluded) up to the method's
    // declared count (single = 1, multi = count), so a multi-k method fits
    // when the file has at least k main markers and gets the normal
    // `MARKER_COUNT_UNMET` only when the file has fewer. Step 4's block
    // always carries the ranking facts — and, when its `top`/`offered` are
    // empty (a ranking answer with nothing offered, or the UI's
    // known-failure `leave_out` block), the explicit `source: step4` says
    // so: it is evaluated through `plan_markers` (marker-choice-leave-out
    // audit — the shared slice over an empty ranking IS Ranked's verdict),
    // never through this step-3 branch.
    if block.source != Some(crate::modules::execution_engine::marker_rank::PlanSource::Step4)
        && matches!(
            block.mode,
            crate::modules::execution_engine::marker_rank::PlanMode::LeaveOut
                | crate::modules::execution_engine::marker_rank::PlanMode::Chosen
        )
        && block.top.is_none()
        && block.offered.is_none()
        && block.error.is_none()
    {
        if matches!(block.mode, crate::modules::execution_engine::marker_rank::PlanMode::LeaveOut) {
            if marker_rank::in_marker_question(kind, count, mains.len()) {
                return Some((
                    Vec::new(),
                    vec![reason_of(ReasonCode::MarkersLeftOut, BTreeMap::new())],
                ));
            }
            return None;
        }
        // Chosen at step 3 (the same mode-only guard): the chosen marker not
        // among the file's main markers keeps today's refusal; in the file,
        // the step-3 planned set is the chosen marker first, then the file's
        // other main markers (deduplicated, companions excluded, `mains`
        // order) up to the declared count — the ranking that step 4 will
        // fill the order in with is not known yet, so the file's own mains
        // stand in. `any` has no declared count and keeps plan_markers'
        // verdict (the chosen marker alone; no count rule for it), `panel`
        // never reaches this branch (not a no-list kind).
        if matches!(kind, MarkerKind::Single | MarkerKind::Multi) {
            let chosen = block.marker.clone().unwrap_or_default();
            if !mains.iter().any(|m| m == &chosen) {
                return Some((
                    Vec::new(),
                    vec![reason_of(
                        ReasonCode::MarkerNotInFile,
                        BTreeMap::from([("marker".to_string(), serde_json::Value::String(chosen))]),
                    )],
                ));
            }
            let declared = match kind {
                MarkerKind::Single => 1usize,
                _ => count as usize,
            };
            let mut used: Vec<&'a InventoryMarker> = Vec::new();
            if let Some(mk) = inv.markers.iter().find(|mk| mk.key == chosen) {
                used.push(mk);
            }
            for name in &mains {
                if used.len() >= declared {
                    break;
                }
                if name == &chosen {
                    continue;
                }
                if let Some(mk) = inv.markers.iter().find(|mk| &mk.key == name) {
                    if !used.iter().any(|u| std::ptr::eq(*u, mk)) {
                        used.push(mk);
                    }
                }
            }
            return Some((used, Vec::new()));
        }
    }
    match marker_rank::plan_markers(kind, count, &mains, block) {
        Ok(names) => {
            // The planned names are the file's own marker keys (the ranking
            // ran on the same canonical file); resolve them in the plan's
            // order. A name the inventory does not carry is not resolved (the
            // planned set came from this same file, so there is none).
            let mut used = Vec::new();
            for name in &names {
                if let Some(mk) = inv.markers.iter().find(|mk| &mk.key == name) {
                    if !used.iter().any(|u: &&InventoryMarker| std::ptr::eq(*u, mk)) {
                        used.push(mk);
                    }
                }
            }
            Some((used, Vec::new()))
        }
        Err(PlanRefusal::LeftOut) => Some((
            Vec::new(),
            vec![reason_of(ReasonCode::MarkersLeftOut, BTreeMap::new())],
        )),
        Err(PlanRefusal::RankingUnavailable { code, message }) => Some((
            Vec::new(),
            vec![reason_of(
                ReasonCode::MarkerRankingUnavailable,
                BTreeMap::from([
                    ("code".to_string(), serde_json::Value::String(code)),
                    ("message".to_string(), serde_json::Value::String(message)),
                ]),
            )],
        )),
        Err(PlanRefusal::ChosenMarkerNotInFile { marker }) => Some((
            Vec::new(),
            vec![reason_of(
                ReasonCode::MarkerNotInFile,
                BTreeMap::from([("marker".to_string(), serde_json::Value::String(marker))]),
            )],
        )),
    }
}

fn reason_of(code: ReasonCode, params: BTreeMap<String, serde_json::Value>) -> Reason {
    Reason {
        code,
        params,
        group_id: None,
    }
}

/// The number of the FILE's main markers (companions excluded, deduplicated)
/// — the count a `MARKER_COUNT_UNMET` reason carries as `file_markers`, so
/// the consumer can say "your file has N" truthfully even when the reason's
/// `found` is a planned slice (the plan's markers, not the file's).
pub(crate) fn file_main_marker_count(inv: &InventoryEligibilityRequest) -> usize {
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for mk in &inv.markers {
        if is_companion(&mk.key) {
            continue;
        }
        keys.insert(mk.key.as_str());
    }
    keys.len()
}

/// The params of a `MARKER_COUNT_UNMET` reason: `expected`, `found` (the
/// markers the run would be given — the planned slice under a plan),
/// `file_markers` (the file's own main-marker count; companions excluded)
/// and `markers` (the display names of the markers the run would be given).
pub(crate) fn marker_count_params(
    expected: usize,
    given: &[&InventoryMarker],
    file_markers: usize,
) -> BTreeMap<String, serde_json::Value> {
    BTreeMap::from([
        ("expected".to_string(), serde_json::Value::from(expected as u64)),
        ("found".to_string(), serde_json::Value::from(given.len() as u64)),
        (
            "file_markers".to_string(),
            serde_json::Value::from(file_markers as u64),
        ),
        (
            "markers".to_string(),
            serde_json::Value::Array(
                given
                    .iter()
                    .map(|mk| {
                        let name = if mk.display_name.trim().is_empty() {
                            mk.key.clone()
                        } else {
                            mk.display_name.clone()
                        };
                        serde_json::Value::String(name)
                    })
                    .collect(),
            ),
        ),
    ])
}

/// A method's `MARKER_COUNT_UNMET` reason (its catalogue kind, count and
/// fixed list), or `None` when the file gives it the number it takes.
fn marker_count_reason(
    m: &Method,
    inv: &InventoryEligibilityRequest,
    used: &[&InventoryMarker],
) -> Option<Reason> {
    let (expected, given) = marker_count_unmet(
        m.markers.kind,
        m.markers.count,
        m.required_markers.is_some(),
        used,
        inv,
    )?;
    Some(Reason {
        code: ReasonCode::MarkerCountUnmet,
        params: marker_count_params(expected, &given, file_main_marker_count(inv)),
        group_id: None,
    })
}

/// The structured required-marker resolution of the ENGINE (over the
/// inventory's parsed standard ids — data.py's rules: case-insensitive
/// (system, id) equality, plus the `other`-system name/alias fallback).
struct InventoryResolution<'a> {
    ok: bool,
    missing_ids: Vec<String>,
    fraction: f64,
    /// The inventory markers that satisfied a required entry (the method's
    /// used markers).
    used: Vec<&'a InventoryMarker>,
}

fn inventory_required_match<'a>(
    cat: &Catalogue,
    inv: &'a InventoryEligibilityRequest,
    required: &RequiredMarkers,
) -> InventoryResolution<'a> {
    let req: Vec<&RequiredMarker> = required.markers.iter().filter(|m| !m.id.is_empty()).collect();
    let match_all = matches!(required.match_mode, MatchMode::All);
    let frac = required.min_fraction.max(0.0);
    if req.is_empty() {
        return InventoryResolution {
            ok: false,
            missing_ids: Vec::new(),
            fraction: 0.0,
            used: Vec::new(),
        };
    }
    let mut hit = vec![None::<&'a InventoryMarker>; req.len()];
    for (i, rm) in req.iter().enumerate() {
        let sys = rm.id_system.to_ascii_lowercase();
        let rid = rm.id.trim().to_ascii_lowercase();
        for mk in &inv.markers {
            let ids: BTreeSet<(String, String)> = mk
                .standard_ids
                .iter()
                .map(|sid| (sid.system.to_ascii_lowercase(), sid.id.to_ascii_lowercase()))
                .collect();
            if ids.iter().any(|(s, id)| s == &sys && id == &rid) {
                hit[i] = Some(mk);
                break;
            }
            if sys == "other" && !ids.contains(&(sys.clone(), rid.clone())) {
                // The `other`-system name/alias fallback: the required id is
                // the canonical feature name; the file column answers to it by
                // name (its own names plus the resolved vocabulary marker's
                // names and aliases).
                let names = inventory_names(cat, mk);
                if names.contains(&rid) {
                    hit[i] = Some(mk);
                    break;
                }
            }
        }
    }
    let present: Vec<usize> = (0..req.len()).filter(|i| hit[*i].is_some()).collect();
    let fraction = present.len() as f64 / req.len() as f64;
    let ok = fraction >= if match_all { 1.0 } else { frac - 1e-9 };
    // Pointer-identity dedup (two required entries can resolve to the same
    // file marker via the name/alias fallback; the used set is a set).
    let mut used: Vec<&'a InventoryMarker> = Vec::new();
    for i in &present {
        let mk = hit[*i].expect("present");
        if !used.iter().any(|u| std::ptr::eq(*u, mk)) {
            used.push(mk);
        }
    }
    InventoryResolution {
        ok,
        missing_ids: (0..req.len())
            .filter(|i| !present.contains(i))
            .map(|i| req[i].id.trim().to_ascii_lowercase())
            .collect(),
        fraction,
        used,
    }
}

/// The structured required-marker verdict of one method over the inventory:
/// the `REQUIRED_MARKER_MISSING` reason + its `MissingMarker` rows (vocabulary
/// display names), and the marker the rule resolved to — the INVENTORY path's
/// marker block, shared with the preview's inventory block.
fn required_marker_verdict<'a>(
    cat: &Catalogue,
    inv: &'a InventoryEligibilityRequest,
    required: &RequiredMarkers,
) -> (Vec<Reason>, Vec<MissingMarker>, Vec<&'a InventoryMarker>) {
    let r = inventory_required_match(cat, inv, required);
    let mut reasons = Vec::new();
    let mut missing_markers = Vec::new();
    if !r.ok {
        reasons.push(Reason {
            code: ReasonCode::RequiredMarkerMissing,
            params: BTreeMap::from([
                (
                    "missing".to_string(),
                    serde_json::Value::Array(
                        r.missing_ids
                            .iter()
                            .map(|s| serde_json::Value::String(s.clone()))
                            .collect(),
                    ),
                ),
                ("fraction".to_string(), serde_json::Value::from(r.fraction)),
            ]),
            group_id: None,
        });
        for id in &r.missing_ids {
            let orig = required
                .markers
                .iter()
                .find(|rm| rm.id.trim().to_ascii_lowercase() == *id)
                .cloned()
                .unwrap_or(RequiredMarker {
                    name: String::new(),
                    id_system: String::new(),
                    id: id.clone(),
                });
            let vocab = cat.markers.iter().find(|v| {
                v.system.as_str().eq_ignore_ascii_case(&orig.id_system)
                    && v.id.eq_ignore_ascii_case(&orig.id)
            });
            missing_markers.push(MissingMarker {
                id: orig.id.clone(),
                id_system: orig.id_system.clone(),
                display_name: vocab
                    .map(|v| v.display_name.clone())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| orig.name.clone()),
                group_id: vocab.and_then(|v| v.groups.first().cloned()),
            });
        }
    }
    (reasons, missing_markers, r.used)
}

/// The marker verdicts one method gets from the file inventory in the PREVIEW
/// path (single-marker-choice round 1b): the inventory's marker block —
/// required-marker presence + the count rule (the plan's markers for a
/// no-list method) — WITHOUT any draw coverage. `None` = the request carries
/// no inventory (exactly today's preview verdicts).
fn preview_marker_verdicts(
    cat: &Catalogue,
    inv: Option<&InventoryEligibilityRequest>,
    plan: Option<&crate::modules::execution_engine::marker_rank::PlanBlock>,
    m: &Method,
) -> (Vec<Reason>, Vec<MissingMarker>) {
    let Some(inv) = inv else {
        return (Vec::new(), Vec::new());
    };
    let mut reasons = Vec::new();
    let mut missing_markers = Vec::new();
    if let Some(required) = &m.required_markers {
        let (req_reasons, req_missing, used) = required_marker_verdict(cat, inv, required);
        reasons.extend(req_reasons);
        missing_markers = req_missing;
        if let Some((expected, given)) =
            marker_count_unmet_for_candidates(m.markers.kind, m.markers.count, &used)
        {
            reasons.push(Reason {
                code: ReasonCode::MarkerCountUnmet,
                params: marker_count_params(expected, &given, file_main_marker_count(inv)),
                group_id: None,
            });
        }
        return (reasons, missing_markers);
    }
    // No fixed list: the plan's markers when given, else the file's markers
    // under the single-marker choice rule (the inventory path's plain
    // exact-count rule applies to the run with a plan; the step-3
    // preview has no ranking yet, so a method taking FEWER markers than the
    // file has FITS here and the choice question picks the subset — only a
    // file with fewer main markers than the method takes is a hard refusal,
    // the "needs more markers than your file has" case).
    let mut planned_inv = inv.clone();
    if let Some(block) = plan {
        planned_inv.marker_plan = Some(block.clone());
    }
    match planned_resolution(&planned_inv, m.markers.kind, m.markers.count) {
        Some((used, plan_reasons)) => {
            let refused = !plan_reasons.is_empty();
            reasons.extend(plan_reasons);
            if !refused {
                if let Some((expected, given)) =
                    marker_count_unmet_for_candidates(m.markers.kind, m.markers.count, &used)
                {
                    reasons.push(Reason {
                        code: ReasonCode::MarkerCountUnmet,
                        params: marker_count_params(expected, &given, file_main_marker_count(inv)),
                        group_id: None,
                    });
                }
            }
        }
        None => {
            if let Some((expected, given)) =
                marker_count_unmet(m.markers.kind, m.markers.count, false, &[], inv)
            {
                // The choice rule: a single / multi no-list method that
                // takes FEWER markers than the file has fits at step 3 —
                // the choice question picks the subset. Only a file with
                // FEWER main markers than the method takes is the count
                // refusal. `panel` is NOT in the choice scope: it keeps the
                // exact count rule, both directions.
                let choice_kind =
                    matches!(m.markers.kind, MarkerKind::Single | MarkerKind::Multi);
                if !choice_kind || given.len() < expected {
                    reasons.push(Reason {
                        code: ReasonCode::MarkerCountUnmet,
                        params: marker_count_params(expected, &given, file_main_marker_count(inv)),
                        group_id: None,
                    });
                }
            }
        }
    }
    (reasons, missing_markers)
}

/// The names a file marker answers to for the `other`-system fallback: the
/// column's own names plus the resolved vocabulary marker's names/aliases.
fn inventory_names(cat: &Catalogue, mk: &InventoryMarker) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    names.insert(mk.key.trim().to_ascii_lowercase());
    names.insert(mk.display_name.trim().to_ascii_lowercase());
    for sid in &mk.standard_ids {
        if let Some(v) = cat.markers.iter().find(|v| {
            v.system.as_str().eq_ignore_ascii_case(&sid.system) && v.id.eq_ignore_ascii_case(&sid.id)
        }) {
            names.insert(v.id.to_ascii_lowercase());
            names.insert(v.display_name.trim().to_ascii_lowercase());
            for a in &v.aliases {
                names.insert(a.trim().to_ascii_lowercase());
            }
        }
    }
    names
}

/// The outcome-availability verdicts (the reconcile-grown codes; the priority
/// keeps at most the specific missing-column code and the task-vs-file
/// mismatch from stacking).
fn outcome_reasons(m: &Method, outcomes: &FileOutcomes, reasons: &mut Vec<Reason>) {
    let has_response = outcomes.has_responder && outcomes.has_response_day;
    let has_survival = outcomes.has_event && outcomes.has_survival_day;
    let task_response = m.tasks.iter().any(|t| t.eq_ignore_ascii_case("response"));
    let task_survival = m.tasks.iter().any(|t| t.eq_ignore_ascii_case("survival"));
    // No declared task = any outcome the file carries (the owner's
    // 2026-10-20 rule: task/endpoint are not part of a run — every method
    // runs on every outcome the patients table supports; the earlier
    // "a task-less method covers no file outcome" verdict bases a mismatch
    // on a fact never curated for the real registry — 341 of 359 runnable
    // catalogue methods carry `tasks: []` — see execution-engine DRIFT-1 ITEM-4 #5).
    if m.tasks.is_empty() {
        return;
    }
    if task_response && !has_response {
        reasons.push(Reason {
            code: ReasonCode::ResponseLabelMissing,
            params: BTreeMap::from([(
                "required".to_string(),
                serde_json::Value::String("responder,response_day".to_string()),
            )]),
            group_id: None,
        });
    } else if task_survival && !has_survival {
        reasons.push(Reason {
            code: ReasonCode::SurvivalOutcomeMissing,
            params: BTreeMap::from([(
                "required".to_string(),
                serde_json::Value::String("event,survival_day".to_string()),
            )]),
            group_id: None,
        });
    } else if (has_response || has_survival)
        && !((task_response && has_response) || (task_survival && has_survival))
    {
        reasons.push(Reason {
            code: ReasonCode::TaskIncompatible,
            params: BTreeMap::from([
                (
                    "tasks".to_string(),
                    serde_json::Value::Array(
                        m.tasks.iter().map(|t| serde_json::Value::String(t.clone())).collect(),
                    ),
                ),
                (
                    "file_outcome".to_string(),
                    serde_json::Value::String(
                        if has_response && has_survival {
                            "response,survival"
                        } else if has_response {
                            "response"
                        } else {
                            "survival"
                        }
                        .to_string(),
                    ),
                ),
            ]),
            group_id: None,
        });
    }
}

/// The draw coverage per method: the per-patient draw count across the
/// method's markers is the MAX per-marker count (the inventory counts are per
/// marker, and a visit row carries every marker measured that visit);
/// `needs_baseline` requires a baseline draw of at least one method marker.
/// Returns (coverage, min_draws verdict, patients with no value at all ≤
/// decision day).
fn draw_coverage(
    inv: &InventoryEligibilityRequest,
    m: &Method,
    used: &[&InventoryMarker],
) -> (Coverage, MinDraws, u32) {
    let mut per_patient: BTreeMap<&str, u32> = BTreeMap::new(); // key -> max draws
    let mut baseline: BTreeMap<&str, bool> = BTreeMap::new();
    let mut exact = true;
    for mk in used {
        match &mk.per_patient {
            Some(entries) => {
                for e in entries {
                    let draws = e.baseline_draws + e.ontreatment_draws;
                    let cur = per_patient.get(e.patient_key.as_str()).copied().unwrap_or(0);
                    if draws > cur {
                        per_patient.insert(&e.patient_key, draws);
                    }
                    if e.baseline_draws > 0 {
                        baseline.insert(&e.patient_key, true);
                    }
                }
            }
            None => {
                exact = false;
                break;
            }
        }
    }
    let total = inv.patients;
    let (eligible, no_value, min_draws) = if exact {
        let mut eligible_count: u32 = 0;
        let mut zero_draws: u32 = 0;
        for (key, draws) in &per_patient {
            if *draws == 0 {
                zero_draws += 1;
                continue;
            }
            let has_baseline = baseline.get(key).copied().unwrap_or(false);
            let meets_draws = m.min_draws == 0 || *draws >= m.min_draws;
            if meets_draws && (!m.needs_baseline || has_baseline) {
                eligible_count += 1;
            }
        }
        // Patients outside the per-patient lists have no value of ANY of the
        // method's markers; entries with (0, 0) have values only after the
        // decision day — both fail the decision-day rule.
        let absent = total.saturating_sub(per_patient.len() as u32);
        let no_value_count = zero_draws.saturating_add(absent).min(total);
        let eligible = eligible_count.min(total);
        (
            eligible,
            no_value_count,
            MinDraws {
                required: m.min_draws,
                met: eligible,
                unmet_patients: total - eligible,
            },
        )
    } else {
        // Fallback: marker-level counts only — the draw-PRESENCE cohort
        // (baseline + at least one on-treatment value) is the eligible set;
        // the exactly-N-draws part is not verifiable without per-patient
        // entries (see the module doc; the validator always builds them).
        let mut best_value: u32 = 0;
        let mut best_cohort: u32 = 0;
        for mk in used {
            let cohort = if m.needs_baseline {
                mk.n_patients_with_baseline.min(mk.n_patients_with_ontreatment)
            } else {
                mk.n_patients_with_ontreatment
            };
            if mk.n_patients_with_value > best_value {
                best_value = mk.n_patients_with_value;
                best_cohort = cohort;
            }
        }
        let eligible = best_cohort.min(total);
        let no_value = best_value.saturating_sub(best_cohort).min(total);
        (
            eligible,
            no_value,
            MinDraws {
                required: m.min_draws,
                met: eligible,
                unmet_patients: total - eligible,
            },
        )
    };
    let fraction = if total == 0 {
        0.0
    } else {
        round3(eligible as f64 / total as f64)
    };
    (
        Coverage {
            eligible,
            total,
            fraction,
        },
        min_draws,
        no_value,
    )
}

/// The wire fraction is rounded to 3 decimals (the exact ratio is derivable
/// from `eligible`/`total`; consumers format the display copy themselves —
/// DEC-6 keeps the server text-free).
fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// The status lattice: a hard reason is `cannot_run`; otherwise the draw
/// coverage decides `can_run_some` vs `can_run`. A method with ZERO eligible
/// patients is `cannot_run` (the board's "0 of 94 have them" — a method
/// nobody can run for is not offered at all; the coverage reasons already on
/// the verdict explain WHY), `can_run` only when every patient is eligible.
fn verdict(reasons: &[Reason], eligible: u32, total: u32) -> EligibilityStatus {
    let hard = reasons.iter().any(|r| {
        matches!(
            r.code,
            ReasonCode::NotRunnable
                | ReasonCode::EnvImageMissing
                | ReasonCode::RequiredMarkerMissing
                | ReasonCode::MarkerGroupMissing
                | ReasonCode::DetectionCallMissing
                | ReasonCode::CovariateMissing
                | ReasonCode::CovariateRequiredUnmet
                | ReasonCode::UnitMismatch
                | ReasonCode::TaskIncompatible
                | ReasonCode::ResponseLabelMissing
                | ReasonCode::SurvivalOutcomeMissing
                | ReasonCode::MarkerCountUnmet
                | ReasonCode::DiseaseNotMatched
                | ReasonCode::TreatmentNotMatched
                | ReasonCode::OutcomeNotMatched
        )
    });
    if hard || (total > 0 && eligible == 0) {
        EligibilityStatus::CannotRun
    } else if eligible < total {
        EligibilityStatus::CanRunSome
    } else {
        EligibilityStatus::CanRun
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TEST-MC-1/2/3/4 + TEST-MC-27 — the port fixtures' expected values were
// produced by running data.py on the same strings (INV-2); the lattice cases
// are pinned over handcrafted catalogues so every rule can be exercised
// (a retired method gets no verdict).
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::method_catalogue::catalogue::parse_catalogue;
    use crate::modules::method_catalogue::types::{
        MatchMode, MethodGroup, PatientDrawCounts, StandardId, MethodFilters, UnitFamily,
        CATALOGUE_SCHEMA_VERSION,
    };

    // ---- TEST-MC-1: parse_standard_ids (data.py goldens) ------------------

    #[test]
    fn parse_standard_ids_matches_data_py_goldens() {
        fn set(text: &str) -> Vec<String> {
            parse_standard_ids(text).into_iter().collect()
        }
        // The EXAMPLE-E6 string.
        assert_eq!(
            set("LOINC 2039-6 CEA; gene: VEGFA; UniProt P05109 gene S100A8"),
            vec!["2039-6", "p05109", "s100a8", "vegfa"]
        );
        // TEST-MC-1's fixture texts.
        assert_eq!(set("LOINC 2039-6 CEA"), vec!["2039-6"]);
        assert_eq!(
            set("LOINC 24467-3 CD3+CD4+ (T4 helper) cells [#/volume] in Blood (verified 2026-10-21)"),
            vec!["24467-3"]
        );
        assert_eq!(set("gene: VEGFA"), vec!["vegfa"]);
        assert_eq!(
            set("UniProt P05109 gene S100A8, P06702 gene S100A9"),
            vec!["p05109", "p06702", "s100a8", "s100a9"]
        );
        assert_eq!(set("HMDB0000045"), vec!["hmdb0000045"]);
        assert_eq!(set("MIMAT0000021"), vec!["mimat0000021"]);
        assert_eq!(set("no HGNC term"), Vec::<String>::new());
        // Additional cases the same reference produced (the clause-split, the
        // comma-joined LOINC clause, the stop-word path, the gene fallback).
        assert_eq!(set("LOINC 2039-6, LOINC 2039-7 CEA"), vec!["2039-6", "2039-7"]);
        assert_eq!(set("HGNC: EYA4"), vec!["eya4"]);
        assert_eq!(set("no HGNC id; gene: VEGFA"), vec!["vegfa"]);
        // The clause + stop-word interplay (the "no HGNC term" substitution,
        // the semicolon clause split, the `55-95` LOINC-shaped token inside
        // the LOINC clause).
        assert_eq!(
            set("HGNC term; UniProt P02671; HMDB0000045"),
            vec!["hmdb0000045", "p02671"]
        );
        assert_eq!(set("LOINC 24467-3 CD3+CD4+ 55-95%"), vec!["24467-3", "55-95"]);
        // The adversarial battery (each value is data.py's own output).
        assert_eq!(set("UNIPROT P02671 & UniProt: P02671"), vec!["p02671"]);
        assert_eq!(set("HGNC:0000036"), vec!["0000036"]);
        assert_eq!(set("HGNC 2039-6"), vec!["2039-6"]);
        assert_eq!(set("gene: MIMAT0000021"), vec!["mimat0000021"]);
        assert_eq!(set("LOINC 2039-6;LOINC 2039-6"), vec!["2039-6"]);
        assert_eq!(set("CEA (2039-6)"), Vec::<String>::new()); // no LOINC key in the clause
        assert_eq!(set("UniProt (P05109)"), vec!["p05109"]);
        assert_eq!(set("uniprot P05109 gene S100A8"), vec!["p05109", "s100a8"]);
        assert_eq!(set("HGNC: EYA4 HGNC: GRIA4"), vec!["eya4", "gria4"]);
        assert_eq!(set("HMDB0000045 HMDB0000000045"), vec!["hmdb0000045"]);
        assert_eq!(set("no HGNC gene; UniProt P02671"), vec!["p02671"]);
        assert_eq!(
            set("HGNC id EYA4; HGNC gene GRIA4; MIMAT-0000021"),
            vec!["gria4"]
        );
        assert_eq!(set("LOINC 2039-6; gene: VEGFA; no HGNC id"), vec!["2039-6", "vegfa"]);
        assert_eq!(
            set("gene EYA4 (HGNC EYA4; Eya transcriptional coactivator and phosphatase 4)"),
            vec!["eya4"]
        );
        assert_eq!(set("gene MAP3K14-AS1 (HGNC MAP3K14-AS1; MAP3K14 antisense RNA 1)"), vec!["map3k14-as1"]);
        assert_eq!(set(""), Vec::<String>::new());
    }

    // ---- TEST-MC-2: required_marker_match (data.py goldens) ---------------

    fn req_asm() -> RequiredMarkers {
        RequiredMarkers {
            markers: vec!["EYA4", "GRIA4", "ITGA4", "MAP3K14-AS1", "MSC"]
                .into_iter()
                .map(|id| RequiredMarker {
                    name: format!("{id} cfDNA methylation (%)"),
                    id_system: "HGNC".to_string(),
                    id: id.to_string(),
                })
                .collect(),
            match_mode: MatchMode::All,
            min_fraction: 0.0,
            list_source: "test".to_string(),
        }
    }

    fn asm_row(marker: &str, id: &str, feature: &str, status: &str) -> UnitMarkerRow {
        UnitMarkerRow {
            marker: marker.to_string(),
            standard_id: format!("gene {id} (HGNC {id}; the fixture row)"),
            dataset_features: vec![feature.to_string()],
            status: status.to_string(),
        }
    }

    fn asm_rows() -> Vec<UnitMarkerRow> {
        vec![
            asm_row("EYA4 cfDNA methylation (%)", "EYA4", "EYA4_methylation_percent", "mapped"),
            asm_row("GRIA4 cfDNA methylation (%)", "GRIA4", "GRIA4_methylation_percent", "partly mapped"),
            asm_row("ITGA4 cfDNA methylation (%)", "ITGA4", "ITGA4_methylation_percent", "mapped"),
            asm_row("MAP3K14-AS1 cfDNA methylation (%)", "MAP3K14-AS1", "MAP3K14_AS1_methylation_percent", "mapped"),
            asm_row("MSC cfDNA methylation (%)", "MSC", "MSC_methylation_percent", "mapped"),
        ]
    }

    fn feats(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn required_match_all_five_present_is_ok() {
        // TEST-MC-2: the asm panel all-ok case — every row mapped/partly, all
        // ids in the unit's features.
        let r = required_marker_match(&asm_rows(), &feats(&[
            "EYA4_methylation_percent",
            "GRIA4_methylation_percent",
            "ITGA4_methylation_percent",
            "MAP3K14_AS1_methylation_percent",
            "MSC_methylation_percent",
        ]), &req_asm());
        assert!(r.ok);
        assert_eq!(r.matched_ids, vec!["eya4", "gria4", "itga4", "map3k14-as1", "msc"]);
        assert!(r.missing_ids.is_empty());
        assert_eq!(r.features, feats(&[
            "EYA4_methylation_percent",
            "GRIA4_methylation_percent",
            "ITGA4_methylation_percent",
            "MAP3K14_AS1_methylation_percent",
            "MSC_methylation_percent",
        ]));
        assert_eq!(r.fraction, 1.0);
        assert_eq!(r.reason, None);
    }

    #[test]
    fn required_match_two_of_five_is_not_ok() {
        // TEST-MC-2: EYA4 + GRIA4 only (the other rows belong to another
        // modality of the same dataset in data.py terms).
        let r = required_marker_match(
            &asm_rows(),
            &feats(&["EYA4_methylation_percent", "GRIA4_methylation_percent"]),
            &req_asm(),
        );
        assert!(!r.ok);
        assert_eq!(r.matched_ids, vec!["eya4", "gria4"]);
        assert_eq!(r.missing_ids, vec!["itga4", "map3k14-as1", "msc"]);
        assert_eq!(r.fraction, 0.4);
        assert_eq!(r.reason.as_deref(), Some(REQUIRED_MARKERS_NOT_MEASURED));
        assert_eq!(r.features, feats(&["EYA4_methylation_percent", "GRIA4_methylation_percent"]));
    }

    #[test]
    fn required_match_other_system_name_fallback() {
        // TEST-MC-2: the `id_system: other` name/feature fallback — the id is
        // the canonical feature name and the standard_id text parses to no
        // standard id (the "168-gene panel" capture stays irrelevant).
        let req = RequiredMarkers {
            markers: vec![RequiredMarker {
                name: "maximum mutant allele fraction".to_string(),
                id_system: "other".to_string(),
                id: "cfTL_max_maf".to_string(),
            }],
            match_mode: MatchMode::All,
            min_fraction: 0.0,
            list_source: "test".to_string(),
        };
        let rows = vec![UnitMarkerRow {
            marker: "cfTL_max_maf".to_string(),
            standard_id: "max allele fraction of ctDNA by the 168-gene panel (no standard id)"
                .to_string(),
            dataset_features: vec!["cfTL_max_maf".to_string()],
            status: "mapped".to_string(),
        }];
        let r = required_marker_match(&rows, &feats(&["cfTL_max_maf"]), &req);
        assert!(r.ok);
        assert_eq!(r.matched_ids, vec!["cftl_max_maf"]);
        assert_eq!(r.fraction, 1.0);
        // A row of another marker cannot satisfy it.
        let other = vec![UnitMarkerRow {
            marker: "CEA".to_string(),
            standard_id: "LOINC 2039-6 CEA".to_string(),
            dataset_features: vec!["CEA_ng_per_mL".to_string()],
            status: "mapped".to_string(),
        }];
        let r2 = required_marker_match(&other, &feats(&["CEA_ng_per_mL"]), &req);
        assert!(!r2.ok);
        assert_eq!(r2.missing_ids, vec!["cftl_max_maf"]);
    }

    // ---- TEST-MC-3: min_fraction + is_companion ---------------------------

    #[test]
    fn required_match_min_fraction_three_of_five_ok() {
        let req = RequiredMarkers {
            markers: req_asm().markers,
            match_mode: MatchMode::MinFraction,
            min_fraction: 0.5,
            list_source: "test".to_string(),
        };
        let r = required_marker_match(
            &asm_rows(),
            &feats(&[
                "EYA4_methylation_percent",
                "GRIA4_methylation_percent",
                "ITGA4_methylation_percent",
            ]),
            &req,
        );
        assert!(r.ok, "fraction 0.6 >= 0.5");
        assert_eq!(r.fraction, 0.6);
        assert_eq!(r.matched_ids, vec!["eya4", "gria4", "itga4"]);
        assert_eq!(r.missing_ids, vec!["map3k14-as1", "msc"]);
        // And the 0.4 case stays below the bar.
        let r2 = required_marker_match(
            &asm_rows(),
            &feats(&["EYA4_methylation_percent", "GRIA4_methylation_percent"]),
            &req,
        );
        assert!(!r2.ok);
        assert_eq!(r2.fraction, 0.4);
    }

    #[test]
    fn is_companion_matches_the_reference_predicate() {
        assert!(!is_companion("CEA"));
        assert!(is_companion("CEA__detected"));
        assert!(is_companion("CEA__lod"));
        assert!(is_companion("__lod"));
        assert!(!is_companion("x__detected_"));
        // The caller side (data.py's unit feature list) strips companions:
        // the engine's inventory only ever carries measure columns, and the
        // __detected/__lod rows travel as the marker's own companion facts
        // (has_detection_companion) — asserted by the engine test below.
    }

    /// The row-status rule of the port: only rows whose FIRST status word is
    /// `mapped`/`partly` belong to the unit. A row carrying the same standard
    /// id but a status that says the curated marker was NOT mapped is not a
    /// match (data.py skips it the same way — the row is not evidence the
    /// unit measures the marker). The fixture is a ONE-marker required list
    /// (`match: all`), so a single row decides the verdict.
    #[test]
    fn required_match_skips_rows_that_are_not_mapped() {
        fn one_req() -> RequiredMarkers {
            RequiredMarkers {
                markers: vec![RequiredMarker {
                    name: "EYA4 cfDNA methylation (%)".to_string(),
                    id_system: "HGNC".to_string(),
                    id: "EYA4".to_string(),
                }],
                match_mode: MatchMode::All,
                min_fraction: 0.0,
                list_source: "test".to_string(),
            }
        }
        let rows = vec![asm_row(
            "EYA4 cfDNA methylation (%)",
            "EYA4",
            "EYA4_methylation_percent",
            "not mapped",
        )];
        let r = required_marker_match(&rows, &feats(&["EYA4_methylation_percent"]), &one_req());
        assert!(!r.ok);
        assert!(r.matched_ids.is_empty());
        assert_eq!(r.missing_ids, vec!["eya4"]);
        assert_eq!(r.fraction, 0.0);
        assert_eq!(r.reason.as_deref(), Some(REQUIRED_MARKERS_NOT_MEASURED));
        // "partly mapped" IS a unit row (the reference keeps it); the first
        // status word is the discriminator, not the whole string.
        let partly = vec![asm_row(
            "EYA4 cfDNA methylation (%)",
            "EYA4",
            "EYA4_methylation_percent",
            "partly mapped",
        )];
        let r2 = required_marker_match(&partly, &feats(&["EYA4_methylation_percent"]), &one_req());
        assert!(r2.ok, "a partly-mapped row is a unit row");
    }

    /// The empty-required rule of the port: a method whose required list
    /// resolves to no ids is NOT ok (data.py returns
    /// `{ok: false, reason: "required markers not measured"}` — a "no required
    /// markers measured" verdict, never a vacuous pass). The caller rule is
    /// `not m.id` (data.py's `if not m or not m.get("id")`), so an EMPTY id
    /// (not a blank-string one) triggers it.
    #[test]
    fn required_match_empty_required_is_not_measured() {
        let req = RequiredMarkers {
            markers: vec![RequiredMarker {
                name: "no id".to_string(),
                id_system: "HGNC".to_string(),
                id: String::new(),
            }],
            match_mode: MatchMode::All,
            min_fraction: 0.0,
            list_source: "test".to_string(),
        };
        let r = required_marker_match(&asm_rows(), &feats(&["EYA4_methylation_percent"]), &req);
        assert!(!r.ok);
        assert!(r.matched_ids.is_empty());
        assert!(r.missing_ids.is_empty());
        assert_eq!(r.fraction, 0.0);
        assert_eq!(r.reason.as_deref(), Some(REQUIRED_MARKERS_NOT_MEASURED));
        // The engine's inventory resolution carries the same empty-id rule:
        // an all-empty required list is a hard cannot-run, not a vacuous pass.
        let cat = one_method_catalogue(method_json(
            "fx-empty-req",
            &[(
                "required_markers",
                serde_json::json!({
                    "markers": [{"name": "x", "id_system": "HGNC", "id": ""}],
                    "match": "all", "min_fraction": 0.0, "list_source": "t"}),
            )],
        ));
        let v = verdict_of(&cat, &inventory_req(1, vec![], vec![]), "fx-empty-req");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v
            .reasons
            .iter()
            .any(|r| r.code == ReasonCode::RequiredMarkerMissing));
    }

    // ---- catalogue + inventory builders -----------------------------------

    fn groups_json() -> serde_json::Value {
        serde_json::json!([
            {"id": "ctdna", "display_name": "Tumour DNA in blood (ctDNA)"},
            {"id": "methylation-sequencing", "display_name": "Methylation or other sequencing"},
            {"id": "tumour-markers", "display_name": "Tumour markers (CEA, CA 19-9, CA-125, PSA)"}
        ])
    }

    /// A vocabulary marker JSON (the loader's shape).
    fn vocab_json(id: &str, system: &str, unit: &str, groups: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "system": system,
            "display_name": format!("{id} display name"),
            "aliases": [format!("{id}_alias")],
            "groups": groups,
            "unit_family": unit,
            "canonical_unit": "%",
            "n_methods": 1
        })
    }

    /// A full methods[] entry JSON; `overrides` replace the base fields.
    fn method_json(id: &str, overrides: &[(&str, serde_json::Value)]) -> serde_json::Value {
        let mut m = serde_json::json!({
            "id": id,
            "version": "1.0.0",
            "group": "response-call",
            "group_label": "Response call",
            "title": "Rule",
            "summary": "A rule.",
            "paper_title": null,
            "journal": "J",
            "year": 2026,
            "citations": 0,
            "language": "Python",
            "paper_doi": "",
            "spec_status": "verified",
            "frozen_model": false,
            "container": false,
            "runnable": true,
            "gate": {"pass": true, "report_name": format!("{id}.report.md")},
            "env": {"image": format!("ghcr.io/tinnlab/txresbench-{id}:1.0.0"),
                    "digest": "sha256:aa", "contract": "2.0"},
            "markers": {"kind": "any", "count": 0},
            "covariates": "none",
            "min_draws": 1,
            "needs_baseline": false,
            "uses_history": "landmark",
            "fitted": false,
            "saves_model": false,
            "own_outputs": [],
            "tasks": [],
            "required_markers": null,
            "needs_detection_call": false,
            "marker_groups_required": [],
            "disease": {"scope": "group", "groups": ["lung cancer"]},
            "treatment": {"classes": ["immune checkpoint inhibitor"], "confidence": "stated"},
            "description": "d",
            "timing": {"base_seconds_per_fold": 60.0, "benchmarked_units": 1, "quality": "measured"},
            "performance": null,
            "embeds_training_data": false,
            "software": {"language": "R", "packages": {}},
            "licence": "MIT",
            "references": [],
            "params": {}
        });
        for (k, v) in overrides {
            m[(*k).to_string()] = v.clone();
        }
        m
    }

    /// A catalogue with one method, one vocabulary marker and the 3 groups
    /// above (the loader's validation runs, so the entry must be complete).
    /// The `filter_options` fixture carries the two disease categories the
    /// method-filter tests need (`Solid tumours` + `Blood cancers`, with a
    /// disease, a child and a sibling per category) and three treatment
    /// classes.
    fn catalogue_with(methods: serde_json::Value, markers: serde_json::Value) -> Catalogue {
        let doc = serde_json::json!({
            "schema_version": CATALOGUE_SCHEMA_VERSION,
            "generated_from": {"registry_name": "t", "methods_commit": "t",
                "manifest_commit": "t", "results_commit": "t",
                "generated_at": "2026-01-01T00:00:00Z"},
            "methods": methods,
            "markers": markers,
            "groups": groups_json(),
            "filter_options": serde_json::json!({
                "disease_categories": [
                    {"id": "Solid tumours", "diseases": [
                        {"id": "lung cancer", "children": [
                            "non-small cell lung cancer",
                            "small cell lung cancer"
                        ]},
                        {"id": "breast cancer", "children": []}
                    ]},
                    {"id": "Blood cancers", "diseases": [
                        {"id": "lymphoma", "children": ["diffuse large B-cell lymphoma"]}
                    ]}
                ],
                "treatment_classes": [
                    {"id": "immune checkpoint inhibitor", "label": "Immune checkpoint inhibitor"},
                    {"id": "chemotherapy", "label": "Chemotherapy"},
                    {"id": "radiotherapy", "label": "Radiotherapy"}
                ]
            })
        });
        parse_catalogue(serde_json::to_vec(&doc).unwrap().as_slice()).expect("test catalogue")
    }

    fn one_method_catalogue(m: serde_json::Value) -> Catalogue {
        catalogue_with(serde_json::json!([m]), serde_json::json!([]))
    }

    fn sid(system: &str, id: &str) -> StandardId {
        StandardId {
            system: system.to_string(),
            id: id.to_string(),
        }
    }

    fn inv_marker(
        key: &str,
        unit: &str,
        standard_ids: Vec<StandardId>,
        per_patient: Option<Vec<PatientDrawCounts>>,
    ) -> InventoryMarker {
        let n = per_patient.as_ref().map(|p| p.len()).unwrap_or(0) as u32;
        InventoryMarker {
            key: key.to_string(),
            display_name: format!("{key} display name"),
            unit_family: match unit {
                "percent" => UnitFamily::Percent,
                "concentration_mass" => UnitFamily::ConcentrationMass,
                _ => UnitFamily::None,
            },
            standard_ids,
            is_detection_call: false,
            has_detection_companion: false,
            n_patients_with_value: n,
            n_patients_with_baseline: n,
            n_patients_with_ontreatment: n,
            per_patient,
        }
    }

    fn pat(key: &str, baseline: u32, ontreatment: u32) -> PatientDrawCounts {
        PatientDrawCounts {
            patient_key: key.to_string(),
            baseline_draws: baseline,
            ontreatment_draws: ontreatment,
        }
    }

    fn inventory_req(
        patients: u32,
        markers: Vec<InventoryMarker>,
        covariates: Vec<crate::modules::method_catalogue::types::InventoryCovariate>,
    ) -> InventoryEligibilityRequest {
        InventoryEligibilityRequest {
            marker_plan: None,
            patients,
            decision_day: 56.0,
            baseline_max_day: 0.0,
            markers,
            covariates,
            outcomes: None,
            filters: None,
            mode: None,
        }
    }

    fn verdict_of(cat: &Catalogue, req: &InventoryEligibilityRequest, id: &str) -> MethodEligibility {
        let resp = eligibility_for(cat, &EligibilityRequest::Inventory {
            inventory: req.clone(),
        })
        .expect("no unknown filter ids in the fixture");
        resp.methods
            .into_iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("method {id} not found"))
    }

    // ---- TEST-MC-4: the status lattice ------------------------------------

    /// The fixture-world panel method (EYA4 + GRIA4 HGNC, match all,
    /// min_draws 2, needs_baseline) over an inventory that carries the two
    /// methylation markers for 120 of 151 patients (3 draw-days each) and
    /// 2-draw entries for the remaining 31.
    #[test]
    fn lattice_can_run_some_when_draws_leave_patients_out() {
        let m = method_json("fx-panel", &[
            ("required_markers", serde_json::json!({
                "markers": [
                    {"name": "EYA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "EYA4"},
                    {"name": "GRIA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "GRIA4"}
                ],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
            ("min_draws", serde_json::json!(3)),
            ("needs_baseline", serde_json::json!(true)),
            ("marker_groups_required", serde_json::json!(["methylation-sequencing"])),
        ]);
        let cat = one_method_catalogue(m);
        let mut entries: Vec<PatientDrawCounts> = Vec::new();
        for i in 0..120 {
            entries.push(pat(&format!("p{i}"), 1, 2));
        }
        for i in 120..151 {
            entries.push(pat(&format!("p{i}"), 1, 1)); // 2 draws < 3
        }
        let markers = vec![
            inv_marker("EYA4", "percent", vec![sid("HGNC", "EYA4")], Some(entries.clone())),
            inv_marker("GRIA4", "percent", vec![sid("HGNC", "GRIA4")], Some(entries)),
        ];
        let req = inventory_req(151, markers, vec![]);
        let v = verdict_of(&cat, &req, "fx-panel");
        // EXAMPLE-E3's numbers.
        assert_eq!(v.status, EligibilityStatus::CanRunSome);
        assert_eq!(v.coverage.eligible, 120);
        assert_eq!(v.coverage.total, 151);
        assert_eq!(v.coverage.fraction, 0.795);
        assert_eq!(v.min_draws.required, 3);
        assert_eq!(v.min_draws.met, 120);
        assert_eq!(v.min_draws.unmet_patients, 31);
        let codes: Vec<_> = v.reasons.iter().map(|r| r.code).collect();
        assert!(codes.contains(&ReasonCode::MinDrawsUnmet), "{codes:?}");
        assert!(!codes.contains(&ReasonCode::DecisionDayUnmet), "{codes:?}");
        // The estimate is the DEC-7 shape on the run's own CPU count (CM-7:
        // the row time and the run are one number — Auto resolves the host).
        assert_eq!(
            v.estimated_seconds,
            60.0 * 151.0 / 150.0 * 4.0 / host_cpus() as f64
        );
    }

    #[test]
    fn lattice_can_run_when_every_patient_meets_the_rule() {
        let m = method_json("fx-panel", &[
            ("required_markers", serde_json::json!({
                "markers": [
                    {"name": "EYA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "EYA4"},
                    {"name": "GRIA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "GRIA4"}
                ],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
            ("min_draws", serde_json::json!(2)),
            ("needs_baseline", serde_json::json!(true)),
        ]);
        let cat = one_method_catalogue(m);
        let entries = vec![
            pat("p0", 1, 1),
            pat("p1", 1, 2),
            pat("p2", 0, 0), // values only after the decision day
        ];
        let markers = vec![
            inv_marker("EYA4", "percent", vec![sid("HGNC", "EYA4")], Some(entries.clone())),
            inv_marker("GRIA4", "percent", vec![sid("HGNC", "GRIA4")], Some(entries)),
        ];
        let req = inventory_req(3, markers, vec![]);
        let v = verdict_of(&cat, &req, "fx-panel");
        assert_eq!(v.status, EligibilityStatus::CanRunSome);
        assert_eq!(v.coverage.eligible, 2);
        assert_eq!(v.coverage.total, 3);
        assert!(v.coverage.fraction > 0.665 && v.coverage.fraction < 0.668);
        let codes: Vec<_> = v.reasons.iter().map(|r| r.code).collect();
        assert!(codes.contains(&ReasonCode::DecisionDayUnmet), "{codes:?}");

        // All patients covered -> can_run.
        let entries2 = vec![pat("p0", 1, 1), pat("p1", 1, 2), pat("p2", 1, 1)];
        let markers2 = vec![
            inv_marker("EYA4", "percent", vec![sid("HGNC", "EYA4")], Some(entries2.clone())),
            inv_marker("GRIA4", "percent", vec![sid("HGNC", "GRIA4")], Some(entries2)),
        ];
        let req2 = inventory_req(3, markers2, vec![]);
        let v2 = verdict_of(&cat, &req2, "fx-panel");
        assert_eq!(v2.status, EligibilityStatus::CanRun);
        assert_eq!(v2.coverage.eligible, 3);
        assert_eq!(v2.coverage.total, 3);
        assert_eq!(v2.coverage.fraction, 1.0);
        assert!(v2.reasons.is_empty());
    }

    #[test]
    fn lattice_cannot_run_when_a_required_marker_is_absent() {
        let m = method_json("fx-panel", &[
            ("required_markers", serde_json::json!({
                "markers": [
                    {"name": "EYA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "EYA4"},
                    {"name": "GRIA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "GRIA4"}
                ],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
        ]);
        let markers = serde_json::json!([vocab_json("EYA4", "HGNC", "percent", &["methylation-sequencing"])]);
        let cat = catalogue_with(serde_json::json!([m]), markers);
        let entries = vec![pat("p0", 1, 1)];
        let req = inventory_req(1, vec![inv_marker("EYA4", "percent", vec![sid("HGNC", "EYA4")], Some(entries))], vec![]);
        let v = verdict_of(&cat, &req, "fx-panel");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v
            .reasons
            .iter()
            .any(|r| r.code == ReasonCode::RequiredMarkerMissing));
        // The missing entry carries the required marker's name (no vocabulary
        // entry of the fixture catalogue resolves GRIA4) and no group.
        assert_eq!(v.missing_markers.len(), 1);
        assert_eq!(v.missing_markers[0].id, "GRIA4");
        assert_eq!(v.missing_markers[0].id_system, "HGNC");
        assert_eq!(v.missing_markers[0].display_name, "GRIA4 cfDNA methylation (%)");
        assert_eq!(v.missing_markers[0].group_id.as_deref(), None);
    }

    #[test]
    fn lattice_cannot_run_when_required_covariates_absent() {
        let m = method_json("fx-signature", &[
            ("required_markers", serde_json::json!({
                "markers": [{"name": "CEA", "id_system": "LOINC", "id": "2039-6"}],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
            ("covariates", serde_json::json!("required")),
        ]);
        let cat = one_method_catalogue(m);
        let entries = vec![pat("p0", 1, 1)];
        let req = inventory_req(
            1,
            vec![inv_marker("CEA", "concentration_mass", vec![sid("LOINC", "2039-6")], Some(entries))],
            vec![],
        );
        let v = verdict_of(&cat, &req, "fx-signature");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v
            .reasons
            .iter()
            .any(|r| r.code == ReasonCode::CovariateRequiredUnmet));
    }

    #[test]
    fn lattice_cannot_run_on_unit_mismatch() {
        let m = method_json("fx-signature", &[
            ("required_markers", serde_json::json!({
                "markers": [{"name": "CEA", "id_system": "LOINC", "id": "2039-6"}],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
        ]);
        let markers = serde_json::json!([
            vocab_json("2039-6", "LOINC", "concentration_mass", &["tumour-markers"])
        ]);
        let cat = catalogue_with(serde_json::json!([m]), markers);
        let entries = vec![pat("p0", 1, 1)];
        // The file measured CEA as a percent — a different family than the
        // vocabulary's concentration_mass.
        let req = inventory_req(
            1,
            vec![inv_marker("CEA", "percent", vec![sid("LOINC", "2039-6")], Some(entries))],
            vec![],
        );
        let v = verdict_of(&cat, &req, "fx-signature");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::UnitMismatch));
        // Same family is fine.
        let req_ok = inventory_req(
            1,
            vec![inv_marker(
                "CEA",
                "concentration_mass",
                vec![sid("LOINC", "2039-6")],
                Some(vec![pat("p0", 1, 1)]),
            )],
            vec![],
        );
        let v_ok = verdict_of(&cat, &req_ok, "fx-signature");
        assert_eq!(v_ok.status, EligibilityStatus::CanRun);
    }

    #[test]
    fn lattice_cannot_run_when_detection_call_absent() {
        let m = method_json("fx-detect", &[
            ("needs_detection_call", serde_json::json!(true)),
        ]);
        let cat = one_method_catalogue(m);
        let req = inventory_req(
            1,
            vec![inv_marker("measured", "percent", vec![sid("LOINC", "2039-6")], Some(vec![pat("p0", 1, 1)]))],
            vec![],
        );
        let v = verdict_of(&cat, &req, "fx-detect");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::DetectionCallMissing));
        // A companion marker satisfies the call requirement.
        let mut mk = inv_marker("measured", "percent", vec![sid("LOINC", "2039-6")], Some(vec![pat("p0", 1, 1)]));
        mk.has_detection_companion = true;
        let req2 = inventory_req(1, vec![mk], vec![]);
        let v2 = verdict_of(&cat, &req2, "fx-detect");
        assert_eq!(v2.status, EligibilityStatus::CanRun);
    }

    #[test]
    fn retired_method_gets_no_verdict_and_is_not_counted() {
        // A method the list retires (`runnable: false`) leaves every answer:
        // no verdict row, no count in any total.
        let methods = serde_json::json!([
            method_json("fx-live", &[]),
            method_json("fx-retired", &[("runnable", serde_json::json!(false))]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let req = EligibilityRequest::Inventory { inventory: inventory_req(1, vec![], vec![]) };
        let resp = eligibility_for(&cat, &req).expect("no method filters in the fixture");
        assert!(resp.methods.iter().any(|m| m.id == "fx-live"), "non-vacuity: the live method has a verdict");
        assert!(resp.methods.iter().all(|m| m.id != "fx-retired"));
        assert_eq!(
            resp.total_fit + resp.total_some + resp.total_cannot,
            resp.methods.len() as u32
        );
        assert_eq!(resp.methods.len(), 1);
    }

    /// The engine's OWN min_fraction resolution (TEST-MC-3's engine half; the
    /// row-port case above is the data.py-shape seam): a method declaring
    /// `match: "min_fraction"` with 2 required markers is runnable when the
    /// file carries 1 of them (fraction 0.5 ≥ 0.5) — the verdict is the draw
    /// coverage, not a marker failure.
    #[test]
    fn engine_min_fraction_partial_set_is_ok() {
        let m = method_json("fx-panel-minfrac", &[
            ("required_markers", serde_json::json!({
                "markers": [
                    {"name": "EYA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "EYA4"},
                    {"name": "GRIA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "GRIA4"}
                ],
                "match": "min_fraction", "min_fraction": 0.5, "list_source": "t"})),
        ]);
        let markers = serde_json::json!([
            vocab_json("EYA4", "HGNC", "percent", &["methylation-sequencing"])
        ]);
        let cat = catalogue_with(serde_json::json!([m]), markers.clone());
        let entries = vec![pat("p0", 1, 1)];
        let req = inventory_req(
            1,
            vec![inv_marker("EYA4", "percent", vec![sid("HGNC", "EYA4")], Some(entries))],
            vec![],
        );
        let v = verdict_of(&cat, &req, "fx-panel-minfrac");
        assert_eq!(v.status, EligibilityStatus::CanRun);
        assert!(
            !v.reasons.iter().any(|r| r.code == ReasonCode::RequiredMarkerMissing),
            "min_fraction 0.5 with 1-of-2 present is ok: {:?}",
            v.reasons
        );
        // The same method with `match: "all"` fails on the missing second.
        let m2 = method_json("fx-panel-all", &[
            ("required_markers", serde_json::json!({
                "markers": [
                    {"name": "EYA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "EYA4"},
                    {"name": "GRIA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "GRIA4"}
                ],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
        ]);
        let cat2 = catalogue_with(serde_json::json!([m2]), markers);
        let req2 = inventory_req(
            1,
            vec![inv_marker("EYA4", "percent", vec![sid("HGNC", "EYA4")], Some(vec![pat("p0", 1, 1)]))],
            vec![],
        );
        let v2 = verdict_of(&cat2, &req2, "fx-panel-all");
        assert_eq!(v2.status, EligibilityStatus::CannotRun);
        assert!(v2.reasons.iter().any(|r| r.code == ReasonCode::RequiredMarkerMissing));
    }

    /// The engine's `other`-system name/alias fallback (TEST-MC-2's engine
    /// half): a required marker with an assay-defined id (`id_system: "other"`)
    /// is answered by a file marker whose RESOLVED VOCABULARY entry carries the
    /// required id as an ALIAS — the column name and id alone do not match.
    #[test]
    fn engine_other_system_fallback_uses_vocabulary_aliases() {
        let m = method_json("fx-other", &[
            ("required_markers", serde_json::json!({
                "markers": [{"name": "maximum mutant allele fraction",
                             "id_system": "other", "id": "max_maf"}],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
        ]);
        // The vocabulary entry's id is the canonical feature name; the
        // REQUIRED id is only one of its aliases (the join-offer surface).
        let markers = serde_json::json!([{
            "id": "cfTL_max_maf",
            "system": "OTHER",
            "display_name": "maximum mutant allele fraction",
            "aliases": ["max_maf", "cfTL_max_maf"],
            "groups": ["ctdna"],
            "unit_family": "percent",
            "canonical_unit": "%",
            "n_methods": 1
        }]);
        let cat = catalogue_with(serde_json::json!([m]), markers);
        // The file marker is named nothing like the required id and its own
        // standard id is the canonical name (not the alias): only the alias
        // surface of the vocabulary entry answers the required id.
        let marker = InventoryMarker {
            key: "mut_af".to_string(),
            display_name: "mutant allele fraction".to_string(),
            unit_family: UnitFamily::Percent,
            standard_ids: vec![sid("OTHER", "cfTL_max_maf")],
            is_detection_call: false,
            has_detection_companion: false,
            n_patients_with_value: 1,
            n_patients_with_baseline: 1,
            n_patients_with_ontreatment: 1,
            per_patient: Some(vec![pat("p0", 1, 1)]),
        };
        let req = inventory_req(1, vec![marker], vec![]);
        let v = verdict_of(&cat, &req, "fx-other");
        assert_eq!(
            v.status,
            EligibilityStatus::CanRun,
            "the vocabulary alias resolves the other-system id: {:?}",
            v.reasons
        );
        // Without the vocabulary entry (no alias to resolve) the same column
        // is NOT a match — the required id never appears in any name set.
        let cat2 = one_method_catalogue(m);
        let req2 = inventory_req(1, vec![InventoryMarker {
            key: "mut_af".to_string(),
            display_name: "mutant allele fraction".to_string(),
            unit_family: UnitFamily::Percent,
            standard_ids: vec![sid("OTHER", "cfTL_max_maf")],
            is_detection_call: false,
            has_detection_companion: false,
            n_patients_with_value: 1,
            n_patients_with_baseline: 1,
            n_patients_with_ontreatment: 1,
            per_patient: Some(vec![pat("p0", 1, 1)]),
        }], vec![]);
        let v2 = verdict_of(&cat2, &req2, "fx-other");
        assert_eq!(v2.status, EligibilityStatus::CannotRun);
        assert!(v2
            .reasons
            .iter()
            .any(|r| r.code == ReasonCode::RequiredMarkerMissing));
    }

    // ---- preview (screen B) -------------------------------------------------

    #[test]
    fn preview_reports_groups_and_draws() {
        let m = method_json("fx-panel", &[
            ("marker_groups_required", serde_json::json!(["methylation-sequencing", "ctdna"])),
            ("min_draws", serde_json::json!(3)),
            ("needs_baseline", serde_json::json!(true)),
        ]);
        let methods = serde_json::json!([m, method_json("fx-free", &[]), method_json("fx-nope", &[("runnable", serde_json::json!(false))])]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let preview = PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
            marker_groups: BTreeMap::from([("methylation-sequencing".to_string(), true)]),
            before_treatment: Some("always".to_string()),
            draws_during_treatment: Some(2),
            last_draw_day: Some(56.0),
            filters: MethodFilters::default(),
        };
        let resp = eligibility_for(&cat, &EligibilityRequest::Preview { preview })
            .expect("no method filters in the fixture");
        let v = resp.methods.iter().find(|m| m.id == "fx-panel").unwrap();
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MarkerGroupMissing));
        assert_eq!(v.missing_groups.len(), 1);
        assert_eq!(v.missing_groups[0].group_id, "ctdna");
        let vfree = resp.methods.iter().find(|m| m.id == "fx-free").unwrap();
        assert_eq!(vfree.status, EligibilityStatus::CanRun);
        assert_eq!(resp.total_fit, 1);
        // The retired `fx-nope` has no verdict and is not counted.
        assert!(resp.methods.iter().all(|m| m.id != "fx-nope"));
        assert_eq!(resp.total_cannot, 1);
        assert_eq!(resp.total_some, 0);
    }

    #[test]
    fn preview_unanswered_draws_are_any() {
        // R3-intake-2: an unanswered schedule question is ABSENT, and the
        // preview never assumes a value — the minimum-draws verdict is not
        // applied (3 required draws meet an unanswered count) and the
        // before-treatment question produces no can_run_some split.
        let m = method_json("fx-needs", &[
            ("min_draws", serde_json::json!(3)),
            ("needs_baseline", serde_json::json!(true)),
        ]);
        let cat = one_method_catalogue(m);
        let preview = PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
            marker_groups: BTreeMap::new(),
            before_treatment: None,
            draws_during_treatment: None,
            last_draw_day: None,
            filters: MethodFilters::default(),
        };
        let resp = eligibility_for(&cat, &EligibilityRequest::Preview { preview })
            .expect("no method filters in the fixture");
        assert_eq!(resp.methods[0].status, EligibilityStatus::CanRun);
        assert!(!resp.methods[0].reasons.iter().any(|r| r.code == ReasonCode::MinDrawsUnmet));
        assert_eq!(resp.total_fit, 1);
        assert_eq!(resp.total_some, 0);

        // The same method with ONLY the draw count answered: the verdict
        // applies the known count; the unanswered baseline question adds
        // nothing (and never reclassifies).
        let answered = PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
            marker_groups: BTreeMap::new(),
            before_treatment: None,
            draws_during_treatment: Some(1),
            last_draw_day: None,
            filters: MethodFilters::default(),
        };
        let resp = eligibility_for(&cat, &EligibilityRequest::Preview { preview: answered })
            .expect("no method filters in the fixture");
        assert_eq!(resp.methods[0].status, EligibilityStatus::CannotRun);
        assert!(resp.methods[0].reasons.iter().any(|r| r.code == ReasonCode::MinDrawsUnmet));
    }

    #[test]
    fn preview_sometimes_baseline_is_some() {
        let m = method_json("fx-baseline", &[("needs_baseline", serde_json::json!(true))]);
        let cat = one_method_catalogue(m);
        let preview = PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
            marker_groups: BTreeMap::new(),
            before_treatment: Some("sometimes".to_string()),
            draws_during_treatment: Some(2),
            last_draw_day: Some(56.0),
            filters: MethodFilters::default(),
        };
        let resp = eligibility_for(&cat, &EligibilityRequest::Preview { preview })
            .expect("no method filters in the fixture");
        assert_eq!(resp.methods[0].status, EligibilityStatus::CanRunSome);
        assert_eq!(resp.total_some, 1);
    }

    // ---- TEST-MC-27: the reason-code vocabulary + the outcome codes --------

    #[test]
    fn reason_code_vocabulary_is_the_closed_twenty_one() {
        assert_eq!(
            ReasonCode::ALL.map(|c| c.as_str()).to_vec(),
            vec![
                "REQUIRED_MARKER_MISSING",
                "MARKER_GROUP_MISSING",
                "DETECTION_CALL_MISSING",
                "MIN_DRAWS_UNMET",
                "COVARIATE_MISSING",
                "COVARIATE_REQUIRED_UNMET",
                "UNIT_MISMATCH",
                "DECISION_DAY_UNMET",
                "NOT_RUNNABLE",
                "ENV_IMAGE_MISSING",
                "RUNNER_UNAVAILABLE",
                "TASK_INCOMPATIBLE",
                "RESPONSE_LABEL_MISSING",
                "SURVIVAL_OUTCOME_MISSING",
                "MARKER_COUNT_UNMET",
                "DISEASE_NOT_MATCHED",
                "TREATMENT_NOT_MATCHED",
                "OUTCOME_NOT_MATCHED",
                "MARKERS_LEFT_OUT",
                "MARKER_RANKING_UNAVAILABLE",
                "MARKER_NOT_IN_FILE",
            ]
        );
    }

    // ---- FOLLOW-UP 1: the engine's marker-count rule (hide, don't fail) ----

    /// Three patients with a baseline and two on-treatment draws each.
    fn three_patients() -> Vec<PatientDrawCounts> {
        (0..3).map(|i| pat(&format!("p{i}"), 1, 2)).collect()
    }

    fn plain_marker(key: &str) -> InventoryMarker {
        inv_marker(key, "concentration_mass", vec![], Some(three_patients()))
    }

    fn count_codes(v: &MethodEligibility) -> Vec<ReasonCode> {
        v.reasons.iter().map(|r| r.code).collect()
    }

    fn count_reason(v: &MethodEligibility) -> &Reason {
        v.reasons
            .iter()
            .find(|r| r.code == ReasonCode::MarkerCountUnmet)
            .unwrap_or_else(|| panic!("no MARKER_COUNT_UNMET in {:?}", count_codes(v)))
    }

    /// kelim's shape (one marker, no fixed list) on a file with three markers:
    /// the engine would refuse it (BUNDLE_MARKER_COUNT_UNMET), so the verdict
    /// hides it, naming the expected and found counts and the markers.
    #[test]
    fn single_marker_method_without_a_list_cannot_run_on_three_markers() {
        let m = method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]);
        let cat = one_method_catalogue(m);
        let req = inventory_req(3, vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")], vec![]);
        let v = verdict_of(&cat, &req, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let r = count_reason(&v);
        assert_eq!(r.params["expected"], serde_json::json!(1));
        assert_eq!(r.params["found"], serde_json::json!(3));
        assert_eq!(r.params["file_markers"], serde_json::json!(3));
        assert_eq!(
            r.params["markers"],
            serde_json::json!(["M1 display name", "M2 display name", "M3 display name"])
        );
    }

    /// The same method on a one-marker file runs; a `__detected` companion is
    /// never a main marker (the engine's `is_companion`), but a detection-unit
    /// column under its own name is one (the engine gives it to the method).
    #[test]
    fn single_marker_method_counts_main_markers_like_the_engine() {
        let m = method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]);
        let cat = one_method_catalogue(m);
        let mut companion = plain_marker("M1__detected");
        companion.is_detection_call = true;
        let req = inventory_req(3, vec![plain_marker("M1"), companion], vec![]);
        let v = verdict_of(&cat, &req, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));

        let mut status_column = plain_marker("ctdna_status");
        status_column.is_detection_call = true;
        let req = inventory_req(3, vec![plain_marker("M1"), status_column], vec![]);
        let v = verdict_of(&cat, &req, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(2));
        assert_eq!(count_reason(&v).params["file_markers"], serde_json::json!(2));
    }

    /// A two-marker method without a list runs on exactly two markers only.
    #[test]
    fn multi_marker_method_without_a_list_needs_exactly_its_count() {
        let m = method_json("fx-multi", &[("markers", serde_json::json!({"kind": "multi", "count": 2}))]);
        let cat = one_method_catalogue(m);
        let two = inventory_req(3, vec![plain_marker("M1"), plain_marker("M2")], vec![]);
        let v = verdict_of(&cat, &two, "fx-multi");
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));
        assert_eq!(v.status, EligibilityStatus::CanRun);

        let three = inventory_req(
            3,
            vec![plain_marker("M1"), plain_marker("M2"), plain_marker("M3")],
            vec![],
        );
        let v = verdict_of(&cat, &three, "fx-multi");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(count_reason(&v).params["expected"], serde_json::json!(2));
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(3));
        assert_eq!(count_reason(&v).params["file_markers"], serde_json::json!(3));
    }

    /// A panel whose fixed list names fewer markers than its declared count
    /// (lasso-logistic-mn-nremission's shape) can never get its count: the
    /// list resolves, but the engine would still refuse it.
    #[test]
    fn panel_whose_list_is_shorter_than_its_count_cannot_run() {
        let m = method_json("fx-short-panel", &[
            ("markers", serde_json::json!({"kind": "panel", "count": 2})),
            ("required_markers", serde_json::json!({
                "markers": [{"name": "CEA", "id_system": "LOINC", "id": "2039-6"}],
                "match": "all", "min_fraction": 1.0, "list_source": "t"})),
        ]);
        let cat = one_method_catalogue(m);
        let cea = inv_marker("CEA", "concentration_mass", vec![sid("LOINC", "2039-6")], Some(three_patients()));
        let req = inventory_req(3, vec![cea, plain_marker("M2")], vec![]);
        let v = verdict_of(&cat, &req, "fx-short-panel");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(count_reason(&v).params["expected"], serde_json::json!(2));
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(1));
        assert_eq!(count_reason(&v).params["file_markers"], serde_json::json!(2));
        assert_eq!(count_reason(&v).params["markers"], serde_json::json!(["CEA display name"]));
    }

    /// A fixed list that misses a marker keeps its one reason
    /// (REQUIRED_MARKER_MISSING); a method that takes any number of markers
    /// never gets the count reason.
    #[test]
    fn count_reason_is_not_added_for_a_missing_list_marker_or_an_any_method() {
        let m = method_json("fx-single-list", &[
            ("markers", serde_json::json!({"kind": "single", "count": 1})),
            ("required_markers", serde_json::json!({
                "markers": [{"name": "CA-125", "id_system": "LOINC", "id": "10334-1"}],
                "match": "all", "min_fraction": 1.0, "list_source": "t"})),
        ]);
        let cat = one_method_catalogue(m);
        let req = inventory_req(3, vec![plain_marker("M1"), plain_marker("M2")], vec![]);
        let v = verdict_of(&cat, &req, "fx-single-list");
        assert!(count_codes(&v).contains(&ReasonCode::RequiredMarkerMissing));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));

        let any = one_method_catalogue(method_json("fx-any", &[]));
        let req = inventory_req(
            3,
            vec![plain_marker("M1"), plain_marker("M2"), plain_marker("M3")],
            vec![],
        );
        let v = verdict_of(&any, &req, "fx-any");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
    }

    // ---- round 1b: the marker plan on the inventory/preview requests -------

    fn ranked_block(top: Vec<&str>) -> crate::modules::execution_engine::marker_rank::PlanBlock {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode, PlanSource};
        PlanBlock {
            mode: PlanMode::Ranked,
            marker: None,
            top: Some(top.iter().map(|s| s.to_string()).collect()),
            offered: Some(top.iter().map(|s| s.to_string()).collect()),
            error: None,
            source: Some(PlanSource::Step4),
        }
    }

    /// Each mode + the ranking error + the chosen-not-in-file refusal over the
    /// inventory; a request WITHOUT the block is exactly today's verdict.
    #[test]
    fn inventory_marker_plan_evaluates_no_list_methods_on_planned_markers() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanError, PlanMode};
        let m = method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]);
        let cat = one_method_catalogue(m);
        let three = inventory_req(
            3,
            vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
            vec![],
        );

        // Without the block: today (the count rule hides the method).
        let v = verdict_of(&cat, &three, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(count_codes(&v).contains(&ReasonCode::MarkerCountUnmet));

        // Ranked with the plan's top: the planned top 1 runs (and its
        // coverage/draw checks use that marker).
        let mut req = three.clone();
        req.marker_plan = Some(ranked_block(vec!["M2", "M1", "M3"]));
        let v = verdict_of(&cat, &req, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(v.reasons.is_empty(), "{:?}", count_codes(&v));
        assert_eq!(v.coverage.eligible, 3);

        // Chosen: the planned chosen marker leads.
        let mut chosen = three.clone();
        chosen.marker_plan = Some(PlanBlock {
            mode: PlanMode::Chosen,
            marker: Some("M1".to_string()),
            top: Some(vec!["M2".to_string(), "M1".to_string(), "M3".to_string()]),
            offered: Some(vec!["M2".to_string(), "M1".to_string(), "M3".to_string()]),
            error: None,
            source: None,
        });
        let v = verdict_of(&cat, &chosen, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));

        // A chosen marker the file lacks: the refusal names it (never a
        // selection holding a missing marker — no count reason either).
        let mut missing = three.clone();
        missing.marker_plan = Some(PlanBlock {
            mode: PlanMode::Chosen,
            marker: Some("NOPE".to_string()),
            top: Some(vec!["M2".to_string()]),
            offered: Some(vec!["M2".to_string()]),
            error: None,
            source: None,
        });
        let v = verdict_of(&cat, &missing, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| {
            r.code == ReasonCode::MarkerNotInFile && r.params["marker"] == serde_json::json!("NOPE")
        }));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));

        // A companion name is refused too.
        let mut companion = three.clone();
        companion.marker_plan = Some(PlanBlock {
            mode: PlanMode::Chosen,
            marker: Some("M1__detected".to_string()),
            top: Some(vec!["M2".to_string()]),
            offered: Some(vec!["M2".to_string()]),
            error: None,
            source: None,
        });
        let v = verdict_of(&cat, &companion, "fx-single");
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MarkerNotInFile));

        // LeaveOut: the no-list methods are left out.
        let mut left = three.clone();
        left.marker_plan = Some(PlanBlock {
            mode: PlanMode::LeaveOut,
            marker: None,
            top: None,
            offered: None,
            error: None,
            source: None,
        });
        let v = verdict_of(&cat, &left, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MarkersLeftOut));

        // A ranking error: the refusal carries the plan's code + message.
        let mut erred = three.clone();
        erred.marker_plan = Some(PlanBlock {
            mode: PlanMode::Ranked,
            marker: None,
            top: None,
            offered: None,
            error: Some(PlanError {
                code: "MARKER_RANKING_TOO_FEW".to_string(),
                message: "Fewer than 10 patients have a draw before and during treatment and a known outcome by day 56, so the markers cannot be ranked.".to_string(),
            }),
            source: None,
        });
        let v = verdict_of(&cat, &erred, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| {
            r.code == ReasonCode::MarkerRankingUnavailable
                && r.params["code"] == serde_json::json!("MARKER_RANKING_TOO_FEW")
                && r.params["message"].as_str().unwrap().contains("Fewer than 10 patients")
        }));

        // Multi k with a plan: the planned slice is counted (k 2 gets only
        // the planned 1 when the plan's top carries one → count unmet).
        let multi = one_method_catalogue(method_json("fx-multi", &[("markers", serde_json::json!({"kind": "multi", "count": 2}))]));
        let mut mreq = inventory_req(3, vec![plain_marker("M1"), plain_marker("M2")], vec![]);
        mreq.marker_plan = Some(ranked_block(vec!["M1"]));
        let v = verdict_of(&multi, &mreq, "fx-multi");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(1));
        // The file's own count rides as a separate param: the planned slice is
        // 1, the file has 2 main markers.
        assert_eq!(count_reason(&v).params["file_markers"], serde_json::json!(2));
        // With two planned markers it runs.
        let mut mreq2 = inventory_req(3, vec![plain_marker("M1"), plain_marker("M2")], vec![]);
        mreq2.marker_plan = Some(ranked_block(vec!["M2", "M1"]));
        let v = verdict_of(&multi, &mreq2, "fx-multi");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
    }

    /// The step-3 mode-only `chosen` block (no ranking facts — the ranking is
    /// step 4's): the planned set is the chosen marker first, then the file's
    /// OTHER main markers up to the declared count, so a no-list method fits
    /// when the file has at least its count of main markers and the count
    /// refusal appears only when the file has fewer. `any` keeps today's
    /// verdict (the chosen marker alone; no count rule), and a chosen marker
    /// the file lacks keeps the `MARKER_NOT_IN_FILE` refusal.
    #[test]
    fn step3_chosen_plans_the_chosen_marker_then_the_files_other_mains() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode};
        let single = one_method_catalogue(method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]));
        let multi2 = one_method_catalogue(method_json("fx-multi2", &[("markers", serde_json::json!({"kind": "multi", "count": 2}))]));
        let multi4 = one_method_catalogue(method_json("fx-multi4", &[("markers", serde_json::json!({"kind": "multi", "count": 4}))]));
        let three = inventory_req(
            3,
            vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
            vec![],
        );
        let mode_only_chosen = |marker: &str| PlanBlock {
            mode: PlanMode::Chosen,
            marker: Some(marker.to_string()),
            top: None,
            offered: None,
            error: None,
            source: None,
        };

        // a no-list multi count-2 method on the 3-main-marker file: the
        // step-3 planned set is the chosen marker plus the file's next main
        // marker (no ranking yet), so it FITS — no count unmet, no plan
        // reason.
        let mut mreq = three.clone();
        mreq.marker_plan = Some(mode_only_chosen("M1"));
        let v = verdict_of(&multi2, &mreq, "fx-multi2");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(
            !count_codes(&v).contains(&ReasonCode::MarkerCountUnmet)
                && !count_codes(&v).contains(&ReasonCode::MarkerNotInFile),
            "{:?}",
            count_codes(&v)
        );

        // a single method fits (the chosen marker alone is its count).
        let v = verdict_of(&single, &mreq, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(
            !count_codes(&v).contains(&ReasonCode::MarkerCountUnmet),
            "{:?}",
            count_codes(&v)
        );

        // a multi count-4 method: the file has only 3 main markers, so the
        // planned set stops at 3 and the normal count refusal names both
        // counts (expected 4, found 3, file_markers 3) and the planned
        // markers (the file's mains, chosen first).
        let v = verdict_of(&multi4, &mreq, "fx-multi4");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let r = count_reason(&v);
        assert_eq!(r.params["expected"], serde_json::json!(4));
        assert_eq!(r.params["found"], serde_json::json!(3));
        assert_eq!(r.params["file_markers"], serde_json::json!(3));
        assert_eq!(
            r.params["markers"],
            serde_json::json!(["M1 display name", "M2 display name", "M3 display name"])
        );

        // a chosen marker the file lacks still gets MARKER_NOT_IN_FILE (and
        // never the count reason).
        let mut missing = three.clone();
        missing.marker_plan = Some(mode_only_chosen("NOPE"));
        let v = verdict_of(&multi2, &missing, "fx-multi2");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| {
            r.code == ReasonCode::MarkerNotInFile && r.params["marker"] == serde_json::json!("NOPE")
        }));
        assert!(
            !count_codes(&v).contains(&ReasonCode::MarkerCountUnmet),
            "{:?}",
            count_codes(&v)
        );
    }

    /// The same multi-2 method with a STEP-4 block keeps today's verdict
    /// (the ranking's offered slice decides, never the file's mains): a
    /// step-4 offered list without enough markers still counts the method.
    #[test]
    fn step4_chosen_keeps_the_ranking_slice_verdict() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode, PlanSource};
        let multi2 = one_method_catalogue(method_json("fx-multi2", &[("markers", serde_json::json!({"kind": "multi", "count": 2}))]));
        let three = inventory_req(
            3,
            vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
            vec![],
        );
        let mut mreq = three.clone();
        mreq.marker_plan = Some(PlanBlock {
            mode: PlanMode::Chosen,
            marker: Some("M1".to_string()),
            top: Some(vec!["M1".to_string()]),
            offered: Some(vec!["M1".to_string()]),
            error: None,
            source: Some(PlanSource::Step4),
        });
        let v = verdict_of(&multi2, &mreq, "fx-multi2");
        assert_eq!(v.status, EligibilityStatus::CannotRun, "{:?}", count_codes(&v));
        let r = count_reason(&v);
        assert_eq!(r.params["expected"], serde_json::json!(2));
        assert_eq!(r.params["found"], serde_json::json!(1));
        assert_eq!(r.params["file_markers"], serde_json::json!(3));
    }

    /// marker-choice-leave-out: `LeaveOut` refuses ONLY the methods the
    /// step-3 question names (no-list single/multi taking FEWER markers than
    /// the file has); an exactly-k method and an `any` method are planned
    /// exactly like `Ranked` — the eligibility verdicts and the run agree.
    #[test]
    fn leave_out_refuses_only_the_question_methods() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode, PlanSource};
        let multi3 = one_method_catalogue(method_json("fx-multi3", &[("markers", serde_json::json!({"kind": "multi", "count": 3}))]));
        let any = one_method_catalogue(method_json("fx-any", &[]));
        let three = inventory_req(
            3,
            vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
            vec![],
        );
        // The step-4 block shape (the ranking route's answer): top/offered.
        let leave_ranked = PlanBlock {
            mode: PlanMode::LeaveOut,
            marker: None,
            top: Some(vec!["M1".to_string(), "M2".to_string(), "M3".to_string()]),
            offered: Some(vec!["M1".to_string(), "M2".to_string(), "M3".to_string()]),
            error: None,
            source: Some(PlanSource::Step4),
        };
        let mut mreq = three.clone();
        mreq.marker_plan = Some(leave_ranked.clone());
        let v = verdict_of(&multi3, &mreq, "fx-multi3");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkersLeftOut), "{:?}", count_codes(&v));
        let v = verdict_of(&any, &mreq, "fx-any");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));

        // The step-3 block shape (mode only — no ranking facts yet): the
        // question's single method is refused; the exactly-k and any methods
        // keep the no-plan verdicts (they fit with the file's own markers).
        let mut modeonly = three.clone();
        modeonly.marker_plan = Some(PlanBlock {
            mode: PlanMode::LeaveOut,
            marker: None,
            top: None,
            offered: None,
            error: None,
            source: None,
        });
        let single = one_method_catalogue(method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]));
        let v = verdict_of(&single, &modeonly, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MarkersLeftOut));
        let v = verdict_of(&multi3, &modeonly, "fx-multi3");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkersLeftOut), "{:?}", count_codes(&v));
        let v = verdict_of(&any, &modeonly, "fx-any");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
    }

    /// marker-choice-leave-out audit fix: the "mode-only" rule (a `LeaveOut`
    /// block with no `top`/`offered`/`error` refuses the question's methods
    /// and keeps the no-plan verdicts for exactly-k / any methods) is step
    /// 3's ONLY — a step-4 block flagged `source: step4` whose ranking facts
    /// are empty (a ranked answer with nothing offered) is evaluated through
    /// `plan_markers`, so the exactly-k / any methods get Ranked's verdicts
    /// (the count rule over ZERO planned markers for a multi; no count rule
    /// for an `any`), never the step-3 no-plan can-run.
    #[test]
    fn step4_leave_out_with_an_empty_top_uses_ranked_verdicts() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode, PlanSource};
        let three = inventory_req(
            3,
            vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
            vec![],
        );
        let single = one_method_catalogue(method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]));
        let multi3 = one_method_catalogue(method_json("fx-multi3", &[("markers", serde_json::json!({"kind": "multi", "count": 3}))]));
        let any = one_method_catalogue(method_json("fx-any", &[]));

        // Step 4 + LeaveOut with an EMPTY ranking: the mode-only wire shape,
        // but the explicit source says step 4.
        let mut empty = three.clone();
        empty.marker_plan = Some(PlanBlock {
            mode: PlanMode::LeaveOut,
            marker: None,
            top: None,
            offered: None,
            error: None,
            source: Some(PlanSource::Step4),
        });
        // The question's single method is still left out.
        let v = verdict_of(&single, &empty, "fx-single");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MarkersLeftOut));
        // The exactly-k multi: Ranked's verdict over the empty ranked slice —
        // the count rule sees zero planned markers (found 0), never step 3's
        // no-plan can-run.
        let v = verdict_of(&multi3, &empty, "fx-multi3");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let r = count_reason(&v);
        assert_eq!(r.params["expected"], serde_json::json!(3));
        assert_eq!(r.params["found"], serde_json::json!(0));
        assert_eq!(r.params["file_markers"], serde_json::json!(3));
        // An any method has no count rule: Ranked's verdict over the empty
        // ranked slice (no planned markers → no draws by the decision day),
        // never step 3's no-plan can-run.
        let v = verdict_of(&any, &empty, "fx-any");
        assert!(
            count_codes(&v).contains(&ReasonCode::DecisionDayUnmet),
            "{:?}",
            count_codes(&v)
        );

        // The same under an explicitly Ranked block with an empty ranking:
        // step 4's LeaveOut and Ranked agree (the shared slice rule).
        let mut ranked_empty = three.clone();
        ranked_empty.marker_plan = Some(PlanBlock {
            mode: PlanMode::Ranked,
            marker: None,
            top: None,
            offered: None,
            error: None,
            source: Some(PlanSource::Step4),
        });
        let v = verdict_of(&multi3, &ranked_empty, "fx-multi3");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(0));
        let v_any = verdict_of(&any, &ranked_empty, "fx-any");
        assert_eq!(
            v_any.status, v.status,
            "any: LeaveOut's empty-top verdict equals Ranked's"
        );
    }

    /// marker-choice-leave-out audit fix: `planned_resolution` counts the
    /// file's main markers DEDUPLICATED (a marker the inventory carries
    /// twice is ONE main marker — the engine's `main_markers` rule, and the
    /// same count `file_main_marker_count` reports): an exactly-k multi on a
    /// 3-main-marker file whose inventory repeats a marker must NOT be in
    /// the question.
    #[test]
    fn planned_resolution_counts_main_markers_deduplicated() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode};
        let multi3 = one_method_catalogue(method_json("fx-multi3", &[("markers", serde_json::json!({"kind": "multi", "count": 3}))]));
        let dup = inventory_req(
            3,
            vec![
                plain_marker("M1"),
                plain_marker("M2"),
                plain_marker("M3"),
                plain_marker("M1"),
            ],
            vec![],
        );
        let mut modeonly = dup.clone();
        modeonly.marker_plan = Some(PlanBlock {
            mode: PlanMode::LeaveOut,
            marker: None,
            top: None,
            offered: None,
            error: None,
            source: None,
        });
        let v = verdict_of(&multi3, &modeonly, "fx-multi3");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(
            !count_codes(&v).contains(&ReasonCode::MarkersLeftOut),
            "{:?}",
            count_codes(&v)
        );
    }

    /// Audit fix 5: `panel` is NOT in scope — even a panel WITHOUT a fixed
    /// list keeps today's count rule under a plan block (never the plan's
    /// ranked markers).
    #[test]
    fn panel_keeps_the_count_rule_under_a_marker_plan() {
        let m = method_json("fx-panel", &[("markers", serde_json::json!({"kind": "panel", "count": 2}))]);
        let cat = one_method_catalogue(m);
        let req = inventory_req(3, vec![plain_marker("M1"), plain_marker("M2")], vec![]);
        let mut with_plan = req.clone();
        with_plan.marker_plan = Some(ranked_block(vec!["M1"]));
        // With exactly two file markers the panel runs today; the plan's
        // top-1 must NOT change that (no count reason, no refusal).
        let v = verdict_of(&cat, &with_plan, "fx-panel");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));
        // With three file markers the count rule refuses it (the plan's top
        // marker never enters the verdict).
        let mut three = inventory_req(
            3,
            vec![plain_marker("M1"), plain_marker("M2"), plain_marker("M3")],
            vec![],
        );
        three.marker_plan = Some(ranked_block(vec!["M1"]));
        let v = verdict_of(&cat, &three, "fx-panel");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(count_reason(&v).params["expected"], serde_json::json!(2));
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(3));
        assert_eq!(count_reason(&v).params["file_markers"], serde_json::json!(3));
    }

    /// A multi k gets exactly k markers under a ranked plan (the count rule
    /// then fits on a big file and refuses on a smaller one, naming the
    /// file's OWN marker count — never the planned slice's).
    #[test]
    fn multi_six_gets_six_markers_under_a_ranked_plan() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode, PlanSource};
        let multi6 = one_method_catalogue(method_json("fx-multi6", &[("markers", serde_json::json!({"kind": "multi", "count": 6}))]));
        // The plan block a 10-marker file's ranking carries: top = the display
        // top 5, offered = the full 10.
        let ten: Vec<String> = (1..=10).map(|i| format!("M{i:02}")).collect();
        let top_ten = PlanBlock {
            mode: PlanMode::Ranked,
            marker: None,
            top: Some(ten.iter().take(5).cloned().collect()),
            offered: Some(ten.clone()),
            error: None,
            source: Some(PlanSource::Step4),
        };
        let markers_with = |keys: usize, patients: u32| -> Vec<InventoryMarker> {
            (1..=keys)
                .map(|i| {
                    let mut mk = plain_marker(&format!("M{i:02}"));
                    let rows: Vec<PatientDrawCounts> = (0..patients)
                        .map(|p| pat(&format!("p{p}"), 1, 2))
                        .collect();
                    mk.per_patient = Some(rows.clone());
                    mk.n_patients_with_value = patients;
                    mk.n_patients_with_baseline = patients;
                    mk.n_patients_with_ontreatment = patients;
                    mk
                })
                .collect()
        };
        let mut big = inventory_req(10, markers_with(10, 10), vec![]);
        big.marker_plan = Some(top_ten.clone());
        let v = verdict_of(&multi6, &big, "fx-multi6");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));

        // A 5-marker file's plan offers only 5: the count reason names the
        // file's own 5 (`file_markers`), never the planned slice found by
        // another number.
        let five: Vec<String> = ten.iter().take(5).cloned().collect();
        let top_five = PlanBlock {
            mode: PlanMode::Ranked,
            marker: None,
            top: Some(five.clone()),
            offered: Some(five),
            error: None,
            source: Some(PlanSource::Step4),
        };
        let mut small = inventory_req(5, markers_with(5, 5), vec![]);
        small.marker_plan = Some(top_five);
        let v = verdict_of(&multi6, &small, "fx-multi6");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let r = count_reason(&v);
        assert_eq!(r.params["expected"], serde_json::json!(6));
        assert_eq!(r.params["found"], serde_json::json!(5));
        assert_eq!(r.params["file_markers"], serde_json::json!(5));

        // any keeps the top 5 on the 10-marker file.
        let any = one_method_catalogue(method_json("fx-any", &[]));
        let v = verdict_of(&any, &big, "fx-any");
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
    }

    /// The step-3 preview with the file inventory: the marker verdicts are the
    /// inventory path's (count with the plan; no draw coverage) — and WITHOUT
    /// the inventory block, exactly today. Under the single-marker choice
    /// rule, a no-list method with no plan takes FEWER markers
    /// than the file has fits at step 3 (the choice question picks the
    /// subset); only a method needing MORE is the count refusal.
    #[test]
    fn preview_uses_the_inventory_marker_verdicts_only_with_the_block() {
        use crate::modules::execution_engine::marker_rank::{PlanBlock, PlanMode, PlanSource};
        let m = method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]);
        let cat = one_method_catalogue(m);
        let preview = |inventory: Option<InventoryEligibilityRequest>, plan: Option<PlanBlock>| {
            let p = PreviewEligibilityRequest {
                marker_groups: BTreeMap::new(),
                before_treatment: None,
                draws_during_treatment: None,
                last_draw_day: None,
                filters: MethodFilters::default(),
                inventory: inventory.clone(),
                marker_plan: plan,
            };
            let resp = eligibility_for(&cat, &EligibilityRequest::Preview { preview: p })
                .expect("no filters in the fixture");
            resp.methods.into_iter().next().expect("the one method")
        };

        // Without the inventory block: today (no patient data → CanRun).
        let v = preview(None, None);
        assert_eq!(v.status, EligibilityStatus::CanRun);
        assert!(v.reasons.is_empty(), "{:?}", count_codes(&v));

        let three = inventory_req(
            3,
            vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
            vec![],
        );

        // With the inventory, no plan: a single method takes FEWER markers
        // than the file has, so it fits at step 3 (no count
        // refusal; the choice question picks the one marker).
        let v = preview(Some(three.clone()), None);
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));

        // With the inventory + a ranked plan: the planned top 1 runs.
        let v = preview(Some(three.clone()), Some(ranked_block(vec!["M2", "M1", "M3"])));
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));

        // With the inventory + leave_out: left out.
        let v = preview(
            Some(three.clone()),
            Some(PlanBlock {
                mode: PlanMode::LeaveOut,
                marker: None,
                top: None,
                offered: None,
                error: None,
                source: None,
            }),
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MarkersLeftOut));
    }

    /// The step-3 preview's four marker-count cases on a 3-main-marker file
    /// (each with no plan, the ranked default): single (fewer,
    /// fits), multi 2 (fewer, fits), multi 3 (exactly, fits, no choice), and
    /// multi 5 (needs MORE than the file has — the left-out at step 3, with
    /// the count reason naming `expected` 5 and `found` 3).
    #[test]
    fn preview_marker_count_cases_on_three_markers() {
        let single = one_method_catalogue(method_json("fx-single", &[("markers", serde_json::json!({"kind": "single", "count": 1}))]));
        let multi2 = one_method_catalogue(method_json("fx-multi2", &[("markers", serde_json::json!({"kind": "multi", "count": 2}))]));
        let multi3 = one_method_catalogue(method_json("fx-multi3", &[("markers", serde_json::json!({"kind": "multi", "count": 3}))]));
        let multi5 = one_method_catalogue(method_json("fx-multi5", &[("markers", serde_json::json!({"kind": "multi", "count": 5}))]));
        let preview = |cat: &Catalogue| {
            let p = PreviewEligibilityRequest {
                marker_groups: BTreeMap::new(),
                before_treatment: None,
                draws_during_treatment: None,
                last_draw_day: None,
                filters: MethodFilters::default(),
                inventory: Some(inventory_req(
                    3,
                    vec![plain_marker("M3"), plain_marker("M1"), plain_marker("M2")],
                    vec![],
                )),
                marker_plan: None,
            };
            let resp = eligibility_for(cat, &EligibilityRequest::Preview { preview: p })
                .expect("no filters in the fixture");
            resp.methods.into_iter().next().expect("the one method")
        };

        // (a) single, (b) multi 2: fewer than the file has → fit at step 3.
        for (cat, label) in [(&single, "single"), (&multi2, "multi 2")] {
            let v = preview(cat);
            assert_eq!(v.status, EligibilityStatus::CanRun, "{label}: {:?}", count_codes(&v));
            assert!(
                !count_codes(&v).contains(&ReasonCode::MarkerCountUnmet),
                "{label}: {:?}",
                count_codes(&v)
            );
        }
        // (c) multi 3: exactly the file's count → fits, no refusal.
        let v = preview(&multi3);
        assert_eq!(v.status, EligibilityStatus::CanRun, "{:?}", count_codes(&v));
        assert!(!count_codes(&v).contains(&ReasonCode::MarkerCountUnmet), "{:?}", count_codes(&v));
        // (d) multi 5: needs MORE markers than the file has → the step-3
        // left-out, the count reason with the two counts.
        let v = preview(&multi5);
        assert_eq!(v.status, EligibilityStatus::CannotRun, "{:?}", count_codes(&v));
        let r = count_reason(&v);
        assert_eq!(r.params["expected"], serde_json::json!(5));
        assert_eq!(r.params["found"], serde_json::json!(3));
        assert_eq!(r.params["file_markers"], serde_json::json!(3));

        // A panel no-list method stays OUT of the choice scope: even at
        // step 3 it keeps the exact count rule (found 3 > expected 2 is
        // still a refusal, never a fit).
        let panel = one_method_catalogue(method_json("fx-nopanel", &[("markers", serde_json::json!({"kind": "panel", "count": 2}))]));
        let v = preview(&panel);
        assert_eq!(v.status, EligibilityStatus::CannotRun, "{:?}", count_codes(&v));
        assert_eq!(count_reason(&v).params["expected"], serde_json::json!(2));
        assert_eq!(count_reason(&v).params["found"], serde_json::json!(3));
    }

    fn resp_method(m: serde_json::Value, outcomes: Option<FileOutcomes>) -> (MethodEligibility, Catalogue) {
        let cat = one_method_catalogue(m);
        // The outcome checks do not need patient data — use an empty file
        // (0 patients) so the draw coverage contributes no facts.
        let req = inventory_req(0, vec![], vec![]);
        let mut req2 = req;
        req2.outcomes = outcomes;
        let v = verdict_of(&cat, &req2, &cat.methods[0].id.clone());
        (v, cat)
    }

    #[test]
    fn outcome_availability_codes() {
        let response_method = method_json("fx-response-task", &[("tasks", serde_json::json!(["response"]))]);
        let survival_method = method_json("fx-surv-task", &[("tasks", serde_json::json!(["survival"]))]);

        // A response method on a file without responder/response_day.
        let (v, _c) = resp_method(
            response_method.clone(),
            Some(FileOutcomes { has_responder: false, has_response_day: false, has_event: true, has_survival_day: true }),
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| {
            r.code == ReasonCode::ResponseLabelMissing
                && r.params.get("required").is_some()
        }));

        // A survival method on a file with neither event nor survival day.
        let (v, _c) = resp_method(
            survival_method.clone(),
            Some(FileOutcomes { has_responder: true, has_response_day: true, has_event: false, has_survival_day: false }),
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::SurvivalOutcomeMissing));

        // Task/outcome mismatch: the registry's non-outcome task vocabulary
        // (the fixture methods carry "none"/"optional"/"required" — a task
        // spelling that names no outcome kind) on a file carrying an outcome
        // column: the declared tasks exclude the file's outcome kind.
        let odd_task = method_json("fx-odd-task", &[("tasks", serde_json::json!(["none"]))]);
        let (v, _c) = resp_method(
            odd_task,
            Some(FileOutcomes { has_responder: true, has_response_day: true, has_event: false, has_survival_day: false }),
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(v
            .reasons
            .iter()
            .any(|r| r.code == ReasonCode::TaskIncompatible && r.params.get("tasks").is_some()));

        // Both outcomes present -> the survival method runs.
        let (v, _c) = resp_method(
            survival_method,
            Some(FileOutcomes { has_responder: true, has_response_day: true, has_event: true, has_survival_day: true }),
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);

        // A response-on-response match runs, and the outcome block absent
        // skips the outcome checks entirely.
        let (v, _c) = resp_method(
            response_method.clone(),
            Some(FileOutcomes { has_responder: true, has_response_day: true, has_event: false, has_survival_day: false }),
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);
    }

    #[test]
    fn taskless_method_is_compatible_with_any_file_outcome() {
        // The shipped catalogue carries `tasks: []` for 341 of 359 runnable
        // methods (execution-engine DRIFT-1 ITEM-4 #5); the owner's rule (2026-10-20:
        // task/endpoint are not part of a run — every method runs on every
        // outcome the patients table supports) makes the empty list mean
        // "any outcome", never a TASK_INCOMPATIBLE.
        for outcomes in [
            Some(FileOutcomes { has_responder: true, has_response_day: true, has_event: true, has_survival_day: true }),
            Some(FileOutcomes { has_responder: false, has_response_day: false, has_event: true, has_survival_day: true }),
            Some(FileOutcomes { has_responder: true, has_response_day: true, has_event: false, has_survival_day: false }),
            Some(FileOutcomes { has_responder: false, has_response_day: false, has_event: false, has_survival_day: false }),
            None,
        ] {
            let (v, _c) = resp_method(
                method_json("fx-taskless", &[("tasks", serde_json::json!([]))]),
                outcomes,
            );
            assert!(
                !v.reasons.iter().any(|r| {
                    matches!(r.code, ReasonCode::TaskIncompatible | ReasonCode::ResponseLabelMissing | ReasonCode::SurvivalOutcomeMissing)
                }),
                "task-less method must carry no outcome verdict: {v:?}"
            );
        }
    }

    #[test]
    fn outcome_block_absent_skips_outcome_checks() {
        let m = method_json("fx-response-task", &[("tasks", serde_json::json!(["response"]))]);
        let cat = one_method_catalogue(m);
        let req = inventory_req(0, vec![], vec![]);
        let v = verdict_of(&cat, &req, "fx-response-task");
        // No outcome facts posted -> no outcome-availability verdict (the
        // consumer did not carry them; decode awaits file-validator's grow).
        assert!(v.reasons.is_empty());
        assert_eq!(v.status, EligibilityStatus::CanRun);
    }

    /// The estimation helper is the DEC-7 shape (ITEM-4's endpoint reuses it).
    #[test]
    fn estimate_helper_is_the_dec7_shape() {
        let m = method_json("fx-timing", &[("timing", serde_json::json!({
            "base_seconds_per_fold": 60.0, "benchmarked_units": 1, "quality": "measured"}))]);
        let cat = one_method_catalogue(m);
        let mm = cat.method("fx-timing").unwrap();
        assert_eq!(estimate_seconds_for(mm, 300, 8), 60.0 * 2.0 * 0.5);
        assert_eq!(estimate_seconds_for(mm, 300, 0), 60.0 * 2.0 * 1.0); // 0 -> default
        assert_eq!(estimate_seconds_for(mm, 150, 4), 60.0);
        assert_eq!(estimate_quality_for(mm), TimingQuality::Measured);
    }

    /// crosschecked-chances: the row's `estimated_seconds` is the ONE number
    /// the "Fast only" preset reads, and it carries the cross-check factor in
    /// train mode — a learner at a 30 s base becomes 120 s (over the 60 s
    /// ceiling, so it drops out of Fast on a learning run), a fixed-rule
    /// method stays 30 s, and an absent mode is today's number. The factor is
    /// applied HERE (server-side), never in the UI. The factor belongs to a
    /// `fitted` method that returns its own chance, so the fixture declares
    /// one (`method_json`'s `own_outputs` defaults to []): a fitted
    /// score-only method keeps today's number on a learning run, and the 120 s
    /// expectation below is the own-chance case.
    #[test]
    fn inventory_rows_carry_the_crosscheck_factor_in_train_mode() {
        let learner = method_json("fx-learner", &[
            ("fitted", serde_json::json!(true)),
            ("own_outputs", serde_json::json!(["risk", "p_death_H*"])),
            ("timing", serde_json::json!({
                "base_seconds_per_fold": 30.0, "benchmarked_units": 1, "quality": "measured"})),
        ]);
        let fixed = method_json("fx-rule", &[
            ("timing", serde_json::json!({
                "base_seconds_per_fold": 30.0, "benchmarked_units": 1, "quality": "measured"})),
        ]);
        let cat = catalogue_with(serde_json::json!([learner, fixed]), serde_json::json!([]));
        let entries = vec![pat("p0", 1, 1)];
        let markers = vec![inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries))];
        let base = inventory_req(1, markers, vec![]);

        // Absent mode (old callers): the DEC-7 numbers, factor-free.
        let v = verdict_of(&cat, &base, "fx-learner");
        assert_eq!(
            v.estimated_seconds,
            30.0 * (1.0_f64 / 150.0_f64) * (4.0_f64 / host_cpus() as f64)
        );
        // Train mode: the learner's row is x4 (and 120 s > the 60 s Fast
        // ceiling — the preset membership changes exactly here).
        let mut train = base.clone();
        train.mode = Some(crate::modules::method_catalogue::types::EstimateMode::Train);
        let v = verdict_of(&cat, &train, "fx-learner");
        assert_eq!(
            v.estimated_seconds,
            120.0 * (1.0_f64 / 150.0_f64) * (4.0_f64 / host_cpus() as f64)
        );
        // A fixed-rule method stays at 30 s even in train mode.
        let v = verdict_of(&cat, &train, "fx-rule");
        assert_eq!(
            v.estimated_seconds,
            30.0 * (1.0_f64 / 150.0_f64) * (4.0_f64 / host_cpus() as f64)
        );
    }

    // ---- QA-fixes ITEM-2: the runtime-env stage + the 0-eligible verdict ----

    /// CM-6: a method NO patient is eligible for is `cannot_run` (its
    /// coverage reasons already explain why) — never a selectable
    /// "Can run for some patients" row with 0 coverage.
    #[test]
    fn lattice_zero_eligible_patients_is_cannot_run() {
        let m = method_json("fx-nowhere", &[("min_draws", serde_json::json!(3))]);
        let cat = one_method_catalogue(m);
        // All 94 patients have 2 draws (baseline + one) < 3.
        let entries: Vec<PatientDrawCounts> = (0..94).map(|i| pat(&format!("p{i}"), 1, 1)).collect();
        let markers = vec![
            inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries.clone())),
            inv_marker("M2", "percent", vec![sid("HGNC", "M2")], Some(entries)),
        ];
        let req = inventory_req(94, markers, vec![]);
        let v = verdict_of(&cat, &req, "fx-nowhere");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert_eq!(v.coverage.eligible, 0);
        assert!(v.reasons.iter().any(|r| r.code == ReasonCode::MinDrawsUnmet));
        assert!(!v.reasons.is_empty(), "the why is on the verdict");
    }

    /// CM-1: the runtime-env stage reclassifies every catalogue method with no
    /// published environment to `cannot_run`, pushes
    /// `ENV_IMAGE_MISSING` FIRST (the row's one detail line + the engine's
    /// run-row reason), and counts them in `total_no_env` — the pure engine
    /// (the test seam) carries no env facts. The two ids are REAL manifest
    /// membership facts: `asm-best-change-rule` is one of the 94 published
    /// envs, `bjm` is not.
    #[test]
    fn runtime_env_stage_marks_and_counts_missing_published_envs() {
        let methods = serde_json::json!([
            method_json("asm-best-change-rule", &[]),
            method_json("bjm", &[]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let entries = vec![pat("p0", 1, 1)];
        let markers = vec![
            inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries.clone())),
            inv_marker("M2", "percent", vec![sid("HGNC", "M2")], Some(entries)),
        ];
        let req = inventory_req(1, markers, vec![]);
        let req = EligibilityRequest::Inventory { inventory: req };

        let pure = eligibility_for(&cat, &req).expect("no method filters in the fixture");
        assert_eq!(pure.total_fit, 2, "the pure engine knows no env facts");
        assert_eq!(pure.total_no_env, 0);

        let staged = eligibility_for_runtime(&cat, &crate::modules::method_list::builtin().images, &req)
            .expect("no method filters in the fixture");
        assert_eq!(staged.total_fit, 1, "only the published-env method fits");
        assert_eq!(staged.total_some, 0);
        assert_eq!(staged.total_cannot, 1);
        assert_eq!(staged.total_no_env, 1);

        let ok = staged.methods.iter().find(|m| m.id == "asm-best-change-rule").unwrap();
        assert_eq!(ok.status, EligibilityStatus::CanRun);
        let noenv = staged.methods.iter().find(|m| m.id == "bjm").unwrap();
        assert_eq!(noenv.status, EligibilityStatus::CannotRun);
        assert_eq!(
            noenv.reasons.first().map(|r| r.code),
            Some(ReasonCode::EnvImageMissing),
            "the env fact is the FIRST reason (the row's one detail line)"
        );
    }

    /// The runner stage: `None` (sandbox ready / not booted) returns the
    /// response UNCHANGED — byte-identical JSON, so Linux/macOS and any
    /// pre-boot Windows request keep today's exact answer.
    #[test]
    fn with_runner_none_passes_the_response_through_byte_identically() {
        let methods = serde_json::json!([
            method_json("asm-best-change-rule", &[]),
            method_json("bjm", &[]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let entries = vec![pat("p0", 1, 1)];
        let markers = vec![
            inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries.clone())),
            inv_marker("M2", "percent", vec![sid("HGNC", "M2")], Some(entries)),
        ];
        let req = inventory_req(1, markers, vec![]);
        let req = EligibilityRequest::Inventory { inventory: req };
        let staged = eligibility_for_runtime(&cat, &crate::modules::method_list::builtin().images, &req)
            .expect("no method filters in the fixture");
        let unchanged = with_runner(staged.clone(), None);
        assert_eq!(
            serde_json::to_value(&unchanged).expect("serialize"),
            serde_json::to_value(&staged).expect("serialize"),
            "None leaves the response byte-identical"
        );
        // The runner stage is the last stage: a preview answer keeps its
        // totals too.
        let preview = EligibilityRequest::Preview {
            preview: PreviewEligibilityRequest {
                marker_groups: BTreeMap::new(),
                before_treatment: None,
                draws_during_treatment: None,
                last_draw_day: None,
                filters: MethodFilters::default(),
                inventory: None,
                marker_plan: None,
            },
        };
        let pure = eligibility_for(&cat, &preview).expect("no method filters in the fixture");
        let unchanged = with_runner(pure.clone(), None);
        assert_eq!(
            serde_json::to_value(&unchanged).expect("serialize"),
            serde_json::to_value(&pure).expect("serialize"),
            "None leaves a preview answer byte-identical"
        );
    }

    /// The runner stage: with a sentence (Windows without a usable WSL 2)
    /// EVERY fitting method is `cannot_run` with `RUNNER_UNAVAILABLE` FIRST —
    /// before `ENV_IMAGE_MISSING` when the method has both facts (the env
    /// stage ran first, the runner fact is the one that matters now); the
    /// totals are recomputed and `total_no_env` counts each method once.
    #[test]
    fn with_runner_marks_every_method_cannot_run_with_the_runner_reason_first() {
        let methods = serde_json::json!([
            method_json("asm-best-change-rule", &[]),
            method_json("bjm", &[]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let entries = vec![pat("p0", 1, 1)];
        let markers = vec![
            inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries.clone())),
            inv_marker("M2", "percent", vec![sid("HGNC", "M2")], Some(entries)),
        ];
        let req = inventory_req(1, markers, vec![]);
        let req = EligibilityRequest::Inventory { inventory: req };

        let staged = eligibility_for_runtime(&cat, &crate::modules::method_list::builtin().images, &req)
            .expect("no method filters in the fixture");
        let resp = with_runner(staged, Some("WSL 2 is not installed"));

        assert_eq!(resp.total_fit, 0, "nothing can run: no fits");
        assert_eq!(resp.total_some, 0);
        assert_eq!(resp.total_cannot, 2, "every method is cannot_run");

        let by_id = |id: &str| resp.methods.iter().find(|m| m.id == id).unwrap();
        for m in &resp.methods {
            assert_eq!(m.status, EligibilityStatus::CannotRun, "{}", m.id);
            assert_eq!(
                m.reasons.first().map(|r| r.code),
                Some(ReasonCode::RunnerUnavailable),
                "{}'s first reason is the runner fact",
                m.id
            );
            assert_eq!(
                m.reasons.first().map(|r| &r.params),
                Some(&BTreeMap::new()),
                "{}'s runner reason carries no params",
                m.id
            );
        }

        // The method that ALSO lacks a published environment keeps the env
        // fact, AFTER the runner fact (the runner stage ran after the env
        // stage — RUNNER_UNAVAILABLE before ENV_IMAGE_MISSING).
        let both = by_id("bjm");
        let codes: Vec<ReasonCode> = both.reasons.iter().map(|r| r.code).collect();
        assert_eq!(
            codes,
            vec![ReasonCode::RunnerUnavailable, ReasonCode::EnvImageMissing],
            "the runner fact first, the env fact second"
        );
        let runner_only = by_id("asm-best-change-rule");
        assert!(
            !runner_only
                .reasons
                .iter()
                .any(|r| r.code == ReasonCode::EnvImageMissing),
            "a published-env method only has the runner reason"
        );
        assert_eq!(runner_only.reasons.len(), 1);

        // `total_no_env` counts the methods the app cannot actually start:
        // each method ONCE — both carry the runner fact, one also the env
        // fact, and the count is 2, not 3.
        assert_eq!(resp.total_no_env, 2, "each method counted once");
    }

    /// The TWO-stage composition is in [`runtime_stages_with`] itself (the
    /// function both production entry points call), pinned here: the env
    /// stage FIRST, the runner stage SECOND, so a method with no published
    /// env carries `RUNNER_UNAVAILABLE` BEFORE `ENV_IMAGE_MISSING`. Removing
    /// `with_runner` from the function — or swapping the two stages — makes
    /// this test fail (the runner fact is then not first, or not present).
    #[test]
    fn runtime_stages_with_pushes_runner_first_then_env() {
        let methods = serde_json::json!([
            method_json("asm-best-change-rule", &[]),
            method_json("bjm", &[]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let entries = vec![pat("p0", 1, 1)];
        let markers = vec![
            inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries.clone())),
            inv_marker("M2", "percent", vec![sid("HGNC", "M2")], Some(entries)),
        ];
        let req = inventory_req(1, markers, vec![]);
        let req = EligibilityRequest::Inventory { inventory: req };

        let pure = eligibility_for(&cat, &req).expect("no method filters in the fixture");
        let staged = runtime_stages_with(
            &crate::modules::method_list::builtin().images,
            pure,
            Some("the method runner did not start"),
        );
        assert_eq!(staged.total_cannot, 2, "every method is cannot_run now");
        // The published-env method has ONLY the runner fact (the env stage
        // left it alone); the no-env method has BOTH, runner first.
        let noenv = staged.methods.iter().find(|m| m.id == "bjm").unwrap();
        let codes: Vec<ReasonCode> = noenv.reasons.iter().map(|r| r.code).collect();
        assert_eq!(
            codes,
            vec![ReasonCode::RunnerUnavailable, ReasonCode::EnvImageMissing],
            "the runner fact first, the env fact second — the env stage ran first"
        );
        let pub_env = staged.methods.iter().find(|m| m.id == "asm-best-change-rule").unwrap();
        assert_eq!(pub_env.reasons.len(), 1, "only the runner fact");
        assert_eq!(
            pub_env.reasons.first().map(|r| r.code),
            Some(ReasonCode::RunnerUnavailable)
        );
    }

    /// [`eligibility_with_runner`] (the injectable variant the engine's
    /// classify uses): `Some` marks EVERY verdict `cannot_run` with
    /// `RUNNER_UNAVAILABLE` FIRST and the totals are consistent
    /// (`fit + some + cannot == methods.len()`, `total_no_env` counts each
    /// method once); `None` equals [`eligibility`] field by field (the same
    /// list, the same request) — and on Linux/macOS the real value IS `None`,
    /// so the production path is exactly the `None` shape.
    #[test]
    fn eligibility_with_runner_injects_some_and_none_matches_eligibility() {
        let methods = serde_json::json!([
            method_json("asm-best-change-rule", &[]),
            method_json("bjm", &[]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let entries = vec![pat("p0", 1, 1)];
        let markers = vec![
            inv_marker("M1", "percent", vec![sid("HGNC", "M1")], Some(entries.clone())),
            inv_marker("M2", "percent", vec![sid("HGNC", "M2")], Some(entries)),
        ];
        let req = EligibilityRequest::Inventory { inventory: inventory_req(1, markers, vec![]) };
        let list = MethodList {
            format_version: crate::modules::method_list::format::FORMAT_VERSION,
            sequence: 7,
            assembled_at: String::new(),
            catalogue: cat,
            images: crate::modules::method_list::builtin().images.clone(),
            signer: None,
            sha256: String::new(),
        };

        let staged = eligibility_with_runner(&list, &req, Some("the method runner did not start"));
        assert_eq!(staged.total_fit, 0, "nothing can run: no fits");
        assert_eq!(staged.total_some, 0);
        assert_eq!(staged.total_cannot, staged.methods.len() as u32, "every verdict cannot_run");
        assert_eq!(
            staged.methods.len() as u32,
            staged.total_fit + staged.total_some + staged.total_cannot,
            "the totals are consistent"
        );
        for m in &staged.methods {
            assert_eq!(m.status, EligibilityStatus::CannotRun, "{}", m.id);
            assert_eq!(
                m.reasons.first().map(|r| r.code),
                Some(ReasonCode::RunnerUnavailable),
                "{}'s first reason is the runner fact",
                m.id
            );
        }
        assert_eq!(staged.total_no_env, 2, "each method counted once");
        assert_eq!(staged.method_list_sequence, Some(7), "the named list is answered from");

        // None: byte-identical to the in-process seam's real value (which is
        // None on Linux/macOS and before boot), field by field.
        let none = eligibility_with_runner(&list, &req, None);
        let real = eligibility(&list, &req);
        assert_eq!(
            serde_json::to_value(&none).expect("serialize"),
            serde_json::to_value(&real).expect("serialize"),
            "None equals eligibility()"
        );
        assert_eq!(none.total_fit, real.total_fit);
        assert_eq!(none.total_some, real.total_some);
        assert_eq!(none.total_cannot, real.total_cannot);
        assert_eq!(none.total_no_env, real.total_no_env);
        assert_eq!(none.method_list_sequence, real.method_list_sequence);
        assert_eq!(none.methods.len(), real.methods.len());
        for (a, b) in none.methods.iter().zip(real.methods.iter()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.status, b.status);
            let codes_a: Vec<ReasonCode> = a.reasons.iter().map(|r| r.code).collect();
            let codes_b: Vec<ReasonCode> = b.reasons.iter().map(|r| r.code).collect();
            assert_eq!(codes_a, codes_b, "{}'s reasons", a.id);
        }
    }

    /// The in-process seam names the list it answered from, exactly as the HTTP surface
    /// does (TEST-MC-31 compares the two field by field).
    #[test]
    fn the_in_process_seam_names_its_method_list() {
        let mut list = crate::modules::method_list::builtin().clone();
        list.sequence = 41;
        let req = EligibilityRequest::Preview {
            preview: PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
                marker_groups: BTreeMap::new(),
                before_treatment: None,
                draws_during_treatment: None,
                last_draw_day: None,
                filters: MethodFilters::default(),
            },
        };
        let answer = eligibility(&list, &req);
        assert_eq!(answer.method_list_sequence, Some(41));
        // The seam answers the RUNNABLE rows only — a retired method gets no
        // verdict (it is not offered); the comparison is against the
        // catalogue's runnable rows, not its total row count.
        let runnable = list.catalogue.methods.iter().filter(|m| m.runnable).count();
        assert_eq!(answer.methods.len(), runnable);
        assert_eq!(answer.methods.len(), 359, "the shipped catalogue's runnable rows");
        // The pure engine names no list (it is given a catalogue, not a list).
        assert_eq!(
            eligibility_for(&list.catalogue, &req)
                .expect("no method filters in the fixture")
                .method_list_sequence,
            None
        );
    }

    /// The in-process seam is TOTAL: a request whose filters block names an
    /// unknown disease id returns the SAME response as the same request
    /// without the filters block (the answers are cleared on a copy — they only
    /// choose which methods are OFFERED, not what a run can compute) — never a
    /// panic. The HTTP surface's seat keeps refusing it (the 422 path).
    #[test]
    fn the_seam_ignores_unknown_filters() {
        let cat = one_method_catalogue(method_json("fx-seam", &[]));
        let list = MethodList {
            format_version: crate::modules::method_list::format::FORMAT_VERSION,
            sequence: 7,
            assembled_at: String::new(),
            catalogue: cat,
            images: EnvManifest {
                schema_version: 2,
                generator_version: "t".to_string(),
                base_contract: "2.0".to_string(),
                bases: None,
                envs: Vec::new(),
            },
            signer: None,
            sha256: String::new(),
        };

        let with_answers = EligibilityRequest::Preview {
            preview: filter_preview(MethodFilters {
                disease_group: Some("unknown disease".to_string()),
                ..Default::default()
            }),
        };
        let without_answers = EligibilityRequest::Preview {
            preview: filter_preview(MethodFilters::default()),
        };
        assert_eq!(
            serde_json::to_value(eligibility(&list, &with_answers)).expect("serialize"),
            serde_json::to_value(eligibility(&list, &without_answers)).expect("serialize"),
            "the seam ignores the preview's method filters"
        );

        let mut with_block = inventory_req(1, vec![], vec![]);
        with_block.filters = Some(MethodFilters {
            disease_group: Some("no such node".to_string()),
            ..Default::default()
        });
        let without_block = inventory_req(1, vec![], vec![]);
        assert_eq!(
            serde_json::to_value(eligibility(
                &list,
                &EligibilityRequest::Inventory { inventory: with_block },
            ))
            .expect("serialize"),
            serde_json::to_value(eligibility(
                &list,
                &EligibilityRequest::Inventory { inventory: without_block },
            ))
            .expect("serialize"),
            "the seam ignores the inventory's filters block"
        );

        // The surface's seat still refuses the unknown id (the 422 path).
        assert!(matches!(
            eligibility_calibrated(&list, &with_answers, &calibration::TimingCalibration::empty()),
            Err(MethodFilterError::UnknownDiseaseGroup(_))
        ));
    }

    // ---- the method filters (disease, treatment, what to predict) ----

    /// A preview body carrying only the given method filters (every schedule
    /// question unanswered, so only the method filters are exercised).
    fn filter_preview(ans: MethodFilters) -> PreviewEligibilityRequest {
        PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
            marker_groups: BTreeMap::new(),
            before_treatment: None,
            draws_during_treatment: None,
            last_draw_day: None,
            filters: ans,
        }
    }

    /// The preview verdict of one method (the fixture ids are always valid).
    fn preview_verdict_of(
        cat: &Catalogue,
        preview: &PreviewEligibilityRequest,
        id: &str,
    ) -> MethodEligibility {
        let resp = eligibility_for(cat, &EligibilityRequest::Preview { preview: preview.clone() })
            .expect("valid fixture filter ids");
        resp.methods
            .into_iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("method {id} not found"))
    }

    fn code_names(v: &MethodEligibility) -> Vec<ReasonCode> {
        v.reasons.iter().map(|r| r.code).collect()
    }

    /// `any` scope: every answer kind (disease, child, category id, and the
    /// other category's nodes) fits — an `any` method is never left out.
    #[test]
    fn disease_any_fits_every_answer_kind() {
        let m = method_json("fx-any", &[("disease", serde_json::json!({"scope": "any", "groups": []}))]);
        let cat = one_method_catalogue(m);
        for answer in [
            "lung cancer",
            "non-small cell lung cancer",
            "small cell lung cancer",
            "breast cancer",
            "Solid tumours",
            "lymphoma",
            "diffuse large B-cell lymphoma",
            "Blood cancers",
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    disease_group: Some(answer.to_string()),
                    ..Default::default()
                }),
                "fx-any",
            );
            assert_eq!(v.status, EligibilityStatus::CanRun, "{answer}");
            assert!(!code_names(&v).contains(&ReasonCode::DiseaseNotMatched), "{answer}");
        }
    }

    /// `any-solid-tumour`: fits only the solid-tumour category (a disease
    /// under it, a child under it, or the category id itself); every
    /// blood-cancer node is a `DISEASE_NOT_MATCHED`.
    #[test]
    fn disease_any_solid_tumour_fits_only_the_solid_category() {
        let m = method_json("fx-solid", &[
            ("disease", serde_json::json!({"scope": "any-solid-tumour", "groups": []})),
        ]);
        let cat = one_method_catalogue(m);
        for answer in ["lung cancer", "non-small cell lung cancer", "breast cancer", "Solid tumours"] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    disease_group: Some(answer.to_string()),
                    ..Default::default()
                }),
                "fx-solid",
            );
            assert_eq!(v.status, EligibilityStatus::CanRun, "{answer}");
        }
        for answer in ["lymphoma", "diffuse large B-cell lymphoma", "Blood cancers"] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    disease_group: Some(answer.to_string()),
                    ..Default::default()
                }),
                "fx-solid",
            );
            assert_eq!(v.status, EligibilityStatus::CannotRun, "{answer}");
            let r = v
                .reasons
                .iter()
                .find(|r| r.code == ReasonCode::DiseaseNotMatched)
                .expect("the reason");
            assert_eq!(r.params["made_for"], serde_json::json!("any-solid-tumour"));
            assert_eq!(r.params["answer"], serde_json::json!(answer));
        }
    }

    /// `any-cancer`: fits BOTH categories (solid and blood) — a disease, a
    /// child or a category id of either.
    #[test]
    fn disease_any_cancer_fits_solid_and_blood_categories() {
        let m = method_json("fx-cancer", &[
            ("disease", serde_json::json!({"scope": "any-cancer", "groups": []})),
        ]);
        let cat = one_method_catalogue(m);
        for answer in [
            "lung cancer",
            "non-small cell lung cancer",
            "Solid tumours",
            "lymphoma",
            "diffuse large B-cell lymphoma",
            "Blood cancers",
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    disease_group: Some(answer.to_string()),
                    ..Default::default()
                }),
                "fx-cancer",
            );
            assert_eq!(v.status, EligibilityStatus::CanRun, "{answer}");
            assert!(!code_names(&v).contains(&ReasonCode::DiseaseNotMatched), "{answer}");
        }
    }

    /// `group` scope: fits the answered node itself, a child of the answered
    /// disease (answer = disease includes its children) and the parent of the
    /// answered child (answer = child: the parent-disease method fits). A
    /// SIBLING child's method does NOT fit; a category-id answer fits no
    /// group method.
    #[test]
    fn disease_group_matches_self_children_and_parent_but_not_siblings() {
        let methods = serde_json::json!([
            method_json("fx-lung", &[("disease", serde_json::json!({"scope": "group", "groups": ["lung cancer"]}))]),
            method_json("fx-nsclc", &[("disease", serde_json::json!({"scope": "group", "groups": ["non-small cell lung cancer"]}))]),
            method_json("fx-sclc", &[("disease", serde_json::json!({"scope": "group", "groups": ["small cell lung cancer"]}))]),
            method_json("fx-breast", &[("disease", serde_json::json!({"scope": "group", "groups": ["breast cancer"]}))]),
            method_json("fx-lymphoma", &[("disease", serde_json::json!({"scope": "group", "groups": ["lymphoma"]}))]),
            method_json("fx-two", &[("disease", serde_json::json!({"scope": "group", "groups": ["lung cancer", "breast cancer"]}))]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));

        // Answer = the disease itself: its own method and a method made for
        // one of its CHILDREN fit; another disease's method does not.
        for id in ["fx-lung", "fx-nsclc", "fx-sclc"] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    disease_group: Some("lung cancer".to_string()),
                    ..Default::default()
                }),
                id,
            );
            assert_eq!(v.status, EligibilityStatus::CanRun, "{id} (answer=lung cancer)");
        }
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                disease_group: Some("lung cancer".to_string()),
                ..Default::default()
            }),
            "fx-breast",
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun, "another disease does not fit");
        assert_eq!(
            v.reasons.iter().find(|r| r.code == ReasonCode::DiseaseNotMatched)
                .expect("the reason").params["made_for"],
            serde_json::json!("breast cancer")
        );

        // Answer = a child: its own method and the PARENT disease's method
        // fit; the SIBLING child's method does not.
        for id in ["fx-lung", "fx-nsclc"] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    disease_group: Some("non-small cell lung cancer".to_string()),
                    ..Default::default()
                }),
                id,
            );
            assert_eq!(v.status, EligibilityStatus::CanRun, "{id} (answer=child)");
        }
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                disease_group: Some("non-small cell lung cancer".to_string()),
                ..Default::default()
            }),
            "fx-sclc",
        );
        assert_eq!(
            v.status,
            EligibilityStatus::CannotRun,
            "a method made for a SIBLING child does not fit: {:?}",
            code_names(&v)
        );

        // The parent rule across categories (the other category's child).
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                disease_group: Some("diffuse large B-cell lymphoma".to_string()),
                ..Default::default()
            }),
            "fx-lymphoma",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun, "answer=child of lymphoma");

        // A category-id answer matches NO group method (only any / any-…).
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                disease_group: Some("Solid tumours".to_string()),
                ..Default::default()
            }),
            "fx-lung",
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun, "a category id never fits a group method");

        // `made_for` joins the method's groups; `answer` is the answered id.
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                disease_group: Some("Blood cancers".to_string()),
                ..Default::default()
            }),
            "fx-two",
        );
        let r = v.reasons.iter().find(|r| r.code == ReasonCode::DiseaseNotMatched).expect("reason");
        assert_eq!(r.params["made_for"], serde_json::json!("lung cancer, breast cancer"));
        assert_eq!(r.params["answer"], serde_json::json!("Blood cancers"));
    }

    /// Treatment (stated): overlap stays, no overlap is `TREATMENT_NOT_MATCHED`
    /// with the method's classes and the ticks as params.
    #[test]
    fn treatment_stated_overlap_stays_and_no_overlap_is_left_out() {
        let m = method_json("fx-treat", &[("treatment", serde_json::json!({
            "classes": ["immune checkpoint inhibitor"], "confidence": "stated"}))]);
        let cat = one_method_catalogue(m);
        let status = |ticks: &[&str]| {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    treatment_classes: Some(ticks.iter().map(|s| s.to_string()).collect()),
                    ..Default::default()
                }),
                "fx-treat",
            );
            v
        };
        assert_eq!(status(&["immune checkpoint inhibitor"]).status, EligibilityStatus::CanRun);
        // Overlap on one of several ticks stays.
        assert_eq!(
            status(&["chemotherapy", "immune checkpoint inhibitor"]).status,
            EligibilityStatus::CanRun
        );
        // No overlap → the hard reason with both params.
        let v = status(&["chemotherapy"]);
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let r = v.reasons.iter().find(|r| r.code == ReasonCode::TreatmentNotMatched).expect("reason");
        assert_eq!(r.params["made_for"], serde_json::json!("immune checkpoint inhibitor"));
        assert_eq!(r.params["answer"], serde_json::json!("chemotherapy"));

        // A multi-class method: any shared class stays; none → left out; the
        // joined classes are the `made_for` param.
        let m = method_json("fx-multiclass", &[("treatment", serde_json::json!({
            "classes": ["chemotherapy", "radiotherapy"], "confidence": "stated"}))]);
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                treatment_classes: Some(vec!["radiotherapy".to_string()]),
                ..Default::default()
            }),
            "fx-multiclass",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun, "any shared class stays");
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                treatment_classes: Some(vec!["immune checkpoint inhibitor".to_string()]),
                ..Default::default()
            }),
            "fx-multiclass",
        );
        let r = v.reasons.iter().find(|r| r.code == ReasonCode::TreatmentNotMatched).expect("reason");
        assert_eq!(r.params["made_for"], serde_json::json!("chemotherapy, radiotherapy"));
    }

    /// Inferred classes behave exactly like stated ones (the confidence is
    /// not part of the fit — only the classes are).
    #[test]
    fn treatment_inferred_is_like_stated() {
        let m = method_json("fx-inferred", &[("treatment", serde_json::json!({
            "classes": ["chemotherapy"], "confidence": "inferred"}))]);
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                treatment_classes: Some(vec!["chemotherapy".to_string()]),
                ..Default::default()
            }),
            "fx-inferred",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                treatment_classes: Some(vec!["radiotherapy".to_string()]),
                ..Default::default()
            }),
            "fx-inferred",
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(code_names(&v).contains(&ReasonCode::TreatmentNotMatched));
    }

    /// A `not-stated` method ALWAYS stays (its treatment is unknown — the
    /// ticks can never contradict it).
    #[test]
    fn treatment_not_stated_always_stays() {
        let m = method_json("fx-notstated", &[("treatment", serde_json::json!({
            "classes": [], "confidence": "not-stated"}))]);
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                treatment_classes: Some(vec!["chemotherapy".to_string()]),
                ..Default::default()
            }),
            "fx-notstated",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);
        assert!(!code_names(&v).contains(&ReasonCode::TreatmentNotMatched));
    }

    /// An empty tick list and an absent list both mean "any treatment".
    #[test]
    fn treatment_empty_or_absent_ticks_mean_any() {
        let m = method_json("fx-treat", &[("treatment", serde_json::json!({
            "classes": ["immune checkpoint inhibitor"], "confidence": "stated"}))]);
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(&cat, &filter_preview(MethodFilters::default()), "fx-treat");
        assert_eq!(v.status, EligibilityStatus::CanRun, "absent ticks = any");
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                treatment_classes: Some(Vec::new()),
                ..Default::default()
            }),
            "fx-treat",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun, "empty ticks = any");
    }

    /// What to predict: with no declared outputs (no probability output and
    /// no `call`), the method's group is the only discriminator; a mismatch
    /// is `OUTCOME_NOT_MATCHED` naming both groups (the output widening of
    /// [`serves_group`] has its own tests below).
    #[test]
    fn outcome_matches_only_the_answered_group() {
        let m = method_json("fx-call", &[]); // group: response-call
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::ResponseCall),
                ..Default::default()
            }),
            "fx-call",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);
        let v = preview_verdict_of(&cat, &filter_preview(MethodFilters::default()), "fx-call");
        assert_eq!(v.status, EligibilityStatus::CanRun, "absent group = any");
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::StaticRisk),
                ..Default::default()
            }),
            "fx-call",
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let r = v.reasons.iter().find(|r| r.code == ReasonCode::OutcomeNotMatched).expect("reason");
        assert_eq!(r.params["predicts"], serde_json::json!("response-call"));
        assert_eq!(r.params["answer"], serde_json::json!("static-risk"));
    }

    /// A method is offered under its OWN group for every group (the
    /// group-match arm of [`serves_group`] — the output rules only widen).
    #[test]
    fn own_group_method_is_offered_under_its_own_choice() {
        for (group, wire, label) in [
            (MethodGroup::ResponseCall, "response-call", "Response call"),
            (MethodGroup::ResponseProbability, "response-probability", "Response probability"),
            (MethodGroup::StaticRisk, "static-risk", "Static risk"),
            (MethodGroup::DynamicRisk, "dynamic-risk", "Dynamic risk"),
        ] {
            let id = format!("fx-own-{wire}");
            let m = method_json(&id, &[
                ("group", serde_json::json!(wire)),
                ("group_label", serde_json::json!(label)),
            ]);
            let cat = one_method_catalogue(m);
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                &id,
            );
            assert_eq!(v.status, EligibilityStatus::CanRun, "{group:?} is offered under itself");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A static-risk method declaring `p_no_response` is offered under
    /// ResponseProbability, AND under its own group.
    #[test]
    fn static_risk_declaring_p_no_response_serves_response_probability() {
        let m = method_json("fx-sr-pr", &[
            ("group", serde_json::json!("static-risk")),
            ("group_label", serde_json::json!("Static risk")),
            ("own_outputs", serde_json::json!(["risk", "p_no_response"])),
        ]);
        let cat = one_method_catalogue(m);
        for (group, status) in [
            (MethodGroup::StaticRisk, EligibilityStatus::CanRun),
            (MethodGroup::ResponseProbability, EligibilityStatus::CanRun),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-sr-pr",
            );
            assert_eq!(v.status, status, "offered under {group:?}");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A static-risk method declaring `p_progressive_disease` is offered under
    /// ResponseProbability (the response-probability output serves the
    /// choice), AND under its own group.
    #[test]
    fn static_risk_declaring_p_progressive_disease_serves_response_probability() {
        let m = method_json("fx-sr-pd", &[
            ("group", serde_json::json!("static-risk")),
            ("group_label", serde_json::json!("Static risk")),
            ("own_outputs", serde_json::json!(["risk", "p_progressive_disease"])),
        ]);
        let cat = one_method_catalogue(m);
        for (group, status) in [
            (MethodGroup::StaticRisk, EligibilityStatus::CanRun),
            (MethodGroup::ResponseProbability, EligibilityStatus::CanRun),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-sr-pd",
            );
            assert_eq!(v.status, status, "offered under {group:?}");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A response-probability method declaring a `p_progression_H*` /
    /// `p_death_H*` output is offered under StaticRisk (declared survival
    /// probabilities serve static-risk choices), and still under its own
    /// group. Both the wildcard form and a concrete-horizon form are
    /// exercised.
    #[test]
    fn response_probability_method_declaring_survival_p_serves_static_risk() {
        for (output, id) in [
            ("p_progression_H*", "fx-rp-prog-wild"),
            ("p_death_H*", "fx-rp-death-wild"),
            ("p_progression_H238", "fx-rp-prog-238"),
            ("p_death_H238", "fx-rp-death-238"),
        ] {
            let m = method_json(id, &[
                ("group", serde_json::json!("response-probability")),
                ("group_label", serde_json::json!("Response probability")),
                ("own_outputs", serde_json::json!(["risk", output])),
            ]);
            let cat = one_method_catalogue(m);
            for (group, status) in [
                (MethodGroup::ResponseProbability, EligibilityStatus::CanRun),
                (MethodGroup::StaticRisk, EligibilityStatus::CanRun),
            ] {
                let v = preview_verdict_of(
                    &cat,
                    &filter_preview(MethodFilters {
                        method_group: Some(group),
                        ..Default::default()
                    }),
                    id,
                );
                assert_eq!(v.status, status, "{output}: offered under {group:?}");
                assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
            }
        }
    }

    /// A made-up `…_Hazard` output is NOT a survival-probability output: the
    /// vocabulary is `p_progression_H*` / `p_death_H*` or
    /// `p_progression_H<digits>` / `p_death_H<digits>`, so a response-
    /// probability method declaring `p_death_Hazard` (or its progression
    /// twin) is NOT offered under StaticRisk (the raw `starts_with` check
    /// would have matched the shared prefix).
    #[test]
    fn made_up_hazard_suffix_does_not_serve_static_risk() {
        for (output, id) in [
            ("p_death_Hazard", "fx-rp-death-hazard"),
            ("p_progression_Hazard", "fx-rp-prog-hazard"),
        ] {
            let m = method_json(id, &[
                ("group", serde_json::json!("response-probability")),
                ("group_label", serde_json::json!("Response probability")),
                ("own_outputs", serde_json::json!(["risk", output])),
            ]);
            let cat = one_method_catalogue(m);
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(MethodGroup::StaticRisk),
                    ..Default::default()
                }),
                id,
            );
            assert_eq!(
                v.status,
                EligibilityStatus::CannotRun,
                "{output} is not a survival-probability output"
            );
            assert!(code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A dynamic-risk method declaring `p_death_H*` is offered under
    /// StaticRisk (the survival-probability output serves the static-risk
    /// choice even though the method itself is dynamic).
    #[test]
    fn dynamic_risk_declaring_death_p_serves_static_risk() {
        let m = method_json("fx-dr-sr", &[
            ("group", serde_json::json!("dynamic-risk")),
            ("group_label", serde_json::json!("Dynamic risk")),
            ("own_outputs", serde_json::json!(["risk", "p_death_H*"])),
        ]);
        let cat = one_method_catalogue(m);
        for (group, status) in [
            (MethodGroup::DynamicRisk, EligibilityStatus::CanRun),
            (MethodGroup::StaticRisk, EligibilityStatus::CanRun),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-dr-sr",
            );
            assert_eq!(v.status, status, "offered under {group:?}");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A dynamic-risk method is NOT offered under ResponseProbability unless
    /// it declares a response-probability output (`p_no_response` /
    /// `p_progressive_disease`) — a survival output never serves that choice.
    #[test]
    fn dynamic_risk_not_offered_under_response_probability_unless_p_no_response() {
        let cat = one_method_catalogue(method_json("fx-dr-nowide", &[
            ("group", serde_json::json!("dynamic-risk")),
            ("group_label", serde_json::json!("Dynamic risk")),
            ("own_outputs", serde_json::json!(["risk", "p_death_H238"])),
        ]));
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::ResponseProbability),
                ..Default::default()
            }),
            "fx-dr-nowide",
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(code_names(&v).contains(&ReasonCode::OutcomeNotMatched));

        let cat = one_method_catalogue(method_json("fx-dr-pr", &[
            ("group", serde_json::json!("dynamic-risk")),
            ("group_label", serde_json::json!("Dynamic risk")),
            ("own_outputs", serde_json::json!(["risk", "p_no_response"])),
        ]));
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::ResponseProbability),
                ..Default::default()
            }),
            "fx-dr-pr",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun, "p_no_response serves the choice");
        assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
    }

    /// A score-only method (`own_outputs ["risk"]`) is offered ONLY under its
    /// own group; under another choice it is left out with an
    /// `OUTCOME_NOT_MATCHED` naming its group as `predicts` and the choice as
    /// `answer`.
    #[test]
    fn score_only_method_is_offered_only_under_its_own_group() {
        let m = method_json("fx-score-only", &[
            ("group", serde_json::json!("dynamic-risk")),
            ("group_label", serde_json::json!("Dynamic risk")),
            ("own_outputs", serde_json::json!(["risk"])),
        ]);
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::DynamicRisk),
                ..Default::default()
            }),
            "fx-score-only",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);
        for (group, wire) in [
            (MethodGroup::ResponseProbability, "response-probability"),
            (MethodGroup::StaticRisk, "static-risk"),
            (MethodGroup::ResponseCall, "response-call"),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-score-only",
            );
            assert_eq!(v.status, EligibilityStatus::CannotRun, "not offered under {group:?}");
            let r = v
                .reasons
                .iter()
                .find(|r| r.code == ReasonCode::OutcomeNotMatched)
                .expect("outcome reason");
            assert_eq!(r.params["predicts"], serde_json::json!("dynamic-risk"));
            assert_eq!(r.params["answer"], serde_json::json!(wire));
        }
    }

    /// DynamicRisk is never widened: a static-risk method declaring
    /// `p_death_H*` is NOT offered under DynamicRisk (no output tells
    /// dynamic from static — the choice is group-only).
    #[test]
    fn dynamic_risk_is_never_widened_by_outputs() {
        let m = method_json("fx-sr-dr", &[
            ("group", serde_json::json!("static-risk")),
            ("group_label", serde_json::json!("Static risk")),
            ("own_outputs", serde_json::json!(["risk", "p_death_H*"])),
        ]);
        let cat = one_method_catalogue(m);
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::DynamicRisk),
                ..Default::default()
            }),
            "fx-sr-dr",
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        assert!(code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        // The same method IS offered under StaticRisk (its original choice).
        let v = preview_verdict_of(
            &cat,
            &filter_preview(MethodFilters {
                method_group: Some(MethodGroup::StaticRisk),
                ..Default::default()
            }),
            "fx-sr-dr",
        );
        assert_eq!(v.status, EligibilityStatus::CanRun);
    }

    /// A static-risk method declaring `call` is offered under ResponseCall
    /// (a declared `call` is a yes/no answer about the treatment failing),
    /// AND under its own group.
    #[test]
    fn static_risk_declaring_call_serves_response_call() {
        let m = method_json("fx-sr-rc", &[
            ("group", serde_json::json!("static-risk")),
            ("group_label", serde_json::json!("Static risk")),
            ("own_outputs", serde_json::json!(["risk", "call"])),
        ]);
        let cat = one_method_catalogue(m);
        for (group, status) in [
            (MethodGroup::StaticRisk, EligibilityStatus::CanRun),
            (MethodGroup::ResponseCall, EligibilityStatus::CanRun),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-sr-rc",
            );
            assert_eq!(v.status, status, "offered under {group:?}");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A dynamic-risk method declaring `call` is offered under ResponseCall
    /// too (the `call` output serves the choice regardless of the method's
    /// own group), AND under its own group.
    #[test]
    fn dynamic_risk_declaring_call_serves_response_call() {
        let m = method_json("fx-dr-rc", &[
            ("group", serde_json::json!("dynamic-risk")),
            ("group_label", serde_json::json!("Dynamic risk")),
            ("own_outputs", serde_json::json!(["risk", "call"])),
        ]);
        let cat = one_method_catalogue(m);
        for (group, status) in [
            (MethodGroup::DynamicRisk, EligibilityStatus::CanRun),
            (MethodGroup::ResponseCall, EligibilityStatus::CanRun),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-dr-rc",
            );
            assert_eq!(v.status, status, "offered under {group:?}");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// A response-probability method declaring `call` is offered under
    /// ResponseCall (and still under its own group).
    #[test]
    fn response_probability_declaring_call_serves_response_call() {
        let m = method_json("fx-rp-rc", &[
            ("group", serde_json::json!("response-probability")),
            ("group_label", serde_json::json!("Response probability")),
            ("own_outputs", serde_json::json!(["risk", "call"])),
        ]);
        let cat = one_method_catalogue(m);
        for (group, status) in [
            (MethodGroup::ResponseProbability, EligibilityStatus::CanRun),
            (MethodGroup::ResponseCall, EligibilityStatus::CanRun),
        ] {
            let v = preview_verdict_of(
                &cat,
                &filter_preview(MethodFilters {
                    method_group: Some(group),
                    ..Default::default()
                }),
                "fx-rp-rc",
            );
            assert_eq!(v.status, status, "offered under {group:?}");
            assert!(!code_names(&v).contains(&ReasonCode::OutcomeNotMatched));
        }
    }

    /// The output widening over the SHIPPED catalogue: with the answers set
    /// to only `method_group`, how many of the RUNNABLE methods are offered
    /// under each choice, what the group-alone count is, and that the pure
    /// rule ([`serves_group`]) and the engine verdicts agree. The counts are
    /// pinned AND derived (a catalogue drift in either direction fails); the
    /// ResponseCall offered count (241) includes the runnable methods
    /// declaring a `call` output, while its group-alone count stays 172.
    #[test]
    fn embedded_catalogue_offered_counts_per_choice() {
        let cat = &crate::modules::method_list::builtin().catalogue;
        let runnable: Vec<&Method> = cat.methods.iter().filter(|m| m.runnable).collect();
        assert_eq!(runnable.len(), 359, "the shipped catalogue's runnable rows");
        let choices = [
            (MethodGroup::ResponseCall, 241, 172),
            (MethodGroup::ResponseProbability, 33, 32),
            (MethodGroup::StaticRisk, 146, 106),
            (MethodGroup::DynamicRisk, 49, 49),
        ];
        for (group, offered, group_alone) in choices {
            let by_rule = runnable
                .iter()
                .filter(|m| serves_group(m, group))
                .count();
            assert_eq!(by_rule, offered, "serves_group over the shipped catalogue: {group:?}");
            let resp = eligibility_for(
                cat,
                &EligibilityRequest::Preview {
                    preview: filter_preview(MethodFilters {
                        method_group: Some(group),
                        ..Default::default()
                    }),
                },
            )
            .expect("the shipped vocabulary accepts the group answer");
            assert_eq!(resp.methods.len(), runnable.len(), "every runnable method has a verdict");
            let engine_offered = resp
                .methods
                .iter()
                .filter(|m| !m.reasons.iter().any(|r| r.code == ReasonCode::OutcomeNotMatched))
                .count();
            assert_eq!(engine_offered, offered, "engine offered under {group:?}");
            let alone = runnable.iter().filter(|m| m.group == group).count();
            assert_eq!(alone, group_alone, "group-alone under {group:?}");
        }
    }

    /// An unknown disease or treatment id is an ERROR — never a silent "any"
    /// (the engine's failure variant, the surface's 422 code and message).
    #[test]
    fn unknown_filter_ids_are_errors_never_any() {
        let cat = one_method_catalogue(method_json("fx-any", &[
            ("disease", serde_json::json!({"scope": "any", "groups": []})),
        ]));
        let err = eligibility_for(
            &cat,
            &EligibilityRequest::Preview {
                preview: filter_preview(MethodFilters {
                    disease_group: Some("unknown disease".to_string()),
                    ..Default::default()
                }),
            },
        )
        .expect_err("an unknown disease id is an error");
        assert_eq!(err, MethodFilterError::UnknownDiseaseGroup("unknown disease".to_string()));
        assert_eq!(err.code(), "UNKNOWN_DISEASE_GROUP");
        assert!(err.to_string().contains("unknown disease"), "{err}");

        let err = eligibility_for(
            &cat,
            &EligibilityRequest::Preview {
                preview: filter_preview(MethodFilters {
                    treatment_classes: Some(vec!["statins".to_string()]),
                    ..Default::default()
                }),
            },
        )
        .expect_err("an unknown class id is an error");
        assert_eq!(err, MethodFilterError::UnknownTreatmentClass("statins".to_string()));
        assert_eq!(err.code(), "UNKNOWN_TREATMENT_CLASS");

        // The inventory path refuses it the same way.
        let mut inv = inventory_req(1, vec![], vec![]);
        inv.filters = Some(MethodFilters {
            disease_group: Some("no such node".to_string()),
            ..Default::default()
        });
        let err = eligibility_for(&cat, &EligibilityRequest::Inventory { inventory: inv })
            .expect_err("the inventory path refuses unknown ids too");
        assert_eq!(err.code(), "UNKNOWN_DISEASE_GROUP");

        // The validator (the surface's predicate) is the same one.
        assert_eq!(
            validate_method_filters(
                &cat,
                &MethodFilters {
                    disease_group: Some("nonexistent".to_string()),
                    ..Default::default()
                },
            ),
            Err(MethodFilterError::UnknownDiseaseGroup("nonexistent".to_string()))
        );
        assert_eq!(
            validate_method_filters(
                &cat,
                &MethodFilters {
                    treatment_classes: Some(vec!["statins".to_string()]),
                    ..Default::default()
                },
            ),
            Err(MethodFilterError::UnknownTreatmentClass("statins".to_string()))
        );
    }

    /// Absent method filters leave the verdicts byte-identical to a request
    /// without the fields (the "any" contract is the SAME verdict, not a
    /// different one), for both the preview and the inventory.
    #[test]
    fn absent_filters_are_identical_to_no_filters_block() {
        let methods = serde_json::json!([
            method_json("fx-any", &[]),
            method_json("fx-treat", &[("treatment", serde_json::json!({
                "classes": ["chemotherapy"], "confidence": "stated"}))]),
            method_json("fx-group-need", &[("disease", serde_json::json!({
                "scope": "group", "groups": ["lymphoma"]}))]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));

        let base = eligibility_for(
            &cat,
            &EligibilityRequest::Preview {
                preview: filter_preview(MethodFilters::default()),
            },
        )
        .expect("ok");
        // A body WITHOUT the fields parses to the same all-None block.
        let json = serde_json::json!({
            "marker_groups": {}, "before_treatment": null,
            "draws_during_treatment": null, "last_draw_day": null
        });
        let parsed: EligibilityRequest =
            serde_json::from_value(serde_json::json!({"preview": json})).expect("parse");
        let round = eligibility_for(&cat, &parsed).expect("ok");
        assert_eq!(
            serde_json::to_value(&base).expect("serialize"),
            serde_json::to_value(&round).expect("serialize"),
            "absent answer fields == all-None answers"
        );

        let inv_none = inventory_req(1, vec![], vec![]);
        let mut inv_some = inv_none.clone();
        inv_some.filters = Some(MethodFilters::default());
        let a = eligibility_for(&cat, &EligibilityRequest::Inventory { inventory: inv_none })
            .expect("ok");
        let b = eligibility_for(&cat, &EligibilityRequest::Inventory { inventory: inv_some })
            .expect("ok");
        assert_eq!(
            serde_json::to_value(&a).expect("serialize"),
            serde_json::to_value(&b).expect("serialize"),
            "filters None and filters Some(default) must agree"
        );
        // And a posted body WITHOUT the `filters` key parses to `None`.
        let json = serde_json::json!({
            "patients": 1, "decision_day": 56.0, "baseline_max_day": 0.0,
            "markers": [], "covariates": []
        });
        let parsed: EligibilityRequest =
            serde_json::from_value(serde_json::json!({"inventory": json})).expect("parse");
        let c = eligibility_for(&cat, &parsed).expect("ok");
        assert_eq!(
            serde_json::to_value(&a).expect("serialize"),
            serde_json::to_value(&c).expect("serialize")
        );
    }

    /// The filter reasons are pushed disease → treatment → outcome, BEFORE the
    /// marker-group and draw reasons, each with its params; all three are
    /// HARD (the verdict is `cannot_run`).
    #[test]
    fn filter_reasons_come_first_in_the_fixed_order() {
        let m = method_json("fx-filtered", &[
            ("disease", serde_json::json!({"scope": "group", "groups": ["lymphoma"]})),
            ("treatment", serde_json::json!({"classes": ["chemotherapy"], "confidence": "stated"})),
            ("marker_groups_required", serde_json::json!(["ctdna"])),
            ("min_draws", serde_json::json!(3)),
        ]);
        let cat = one_method_catalogue(m);
        let preview = PreviewEligibilityRequest {
            inventory: None,
            marker_plan: None,
            marker_groups: BTreeMap::new(),
            before_treatment: None,
            draws_during_treatment: Some(2),
            last_draw_day: None,
            filters: MethodFilters {
                disease_group: Some("lung cancer".to_string()),
                treatment_classes: Some(vec!["immune checkpoint inhibitor".to_string()]),
                method_group: Some(MethodGroup::DynamicRisk),
            },
        };
        let v = preview_verdict_of(&cat, &preview, "fx-filtered");
        assert_eq!(
            code_names(&v),
            vec![
                ReasonCode::DiseaseNotMatched,
                ReasonCode::TreatmentNotMatched,
                ReasonCode::OutcomeNotMatched,
                ReasonCode::MarkerGroupMissing,
                ReasonCode::MinDrawsUnmet,
            ],
            "the fixed order: filter reasons before marker/schedule reasons"
        );
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let disease = v.reasons[0].clone();
        assert_eq!(disease.params["made_for"], serde_json::json!("lymphoma"));
        assert_eq!(disease.params["answer"], serde_json::json!("lung cancer"));
        let treatment = v.reasons[1].clone();
        assert_eq!(treatment.params["made_for"], serde_json::json!("chemotherapy"));
        assert_eq!(treatment.params["answer"], serde_json::json!("immune checkpoint inhibitor"));
        let outcome = v.reasons[2].clone();
        assert_eq!(outcome.params["predicts"], serde_json::json!("response-call"));
        assert_eq!(outcome.params["answer"], serde_json::json!("dynamic-risk"));
    }

    /// The inventory verdict applies the method filters the SAME way (the
    /// filter reasons first, before the marker/draw reasons) when `filters` is
    /// present, and not at all when it is absent.
    #[test]
    fn inventory_filter_reasons_precede_marker_reasons() {
        let m = method_json("fx-inv-filters", &[
            ("disease", serde_json::json!({"scope": "group", "groups": ["lung cancer"]})),
            ("required_markers", serde_json::json!({
                "markers": [{"name": "EYA4 cfDNA methylation (%)", "id_system": "HGNC", "id": "EYA4"}],
                "match": "all", "min_fraction": 0.0, "list_source": "t"})),
        ]);
        let markers = serde_json::json!([vocab_json("EYA4", "HGNC", "percent", &["methylation-sequencing"])]);
        let cat = catalogue_with(serde_json::json!([m]), markers);
        let mut req = inventory_req(
            1,
            vec![inv_marker("M1", "percent", vec![], Some(vec![pat("p0", 1, 1)]))],
            vec![],
        );
        req.filters = Some(MethodFilters {
            disease_group: Some("breast cancer".to_string()),
            ..Default::default()
        });
        let v = verdict_of(&cat, &req, "fx-inv-filters");
        assert_eq!(v.status, EligibilityStatus::CannotRun);
        let codes = code_names(&v);
        assert_eq!(codes[0], ReasonCode::DiseaseNotMatched);
        assert!(
            codes
                .iter()
                .position(|c| *c == ReasonCode::RequiredMarkerMissing)
                .is_some_and(|i| i > 0),
            "the filter reason precedes the marker reason: {codes:?}"
        );

        // Without the filters block the SAME method carries no filter reason
        // (the marker verdict stands on its own).
        let mut plain = req.clone();
        plain.filters = None;
        let v2 = verdict_of(&cat, &plain, "fx-inv-filters");
        assert!(!code_names(&v2).contains(&ReasonCode::DiseaseNotMatched));
        assert!(code_names(&v2).contains(&ReasonCode::RequiredMarkerMissing));
        assert_eq!(v2.status, EligibilityStatus::CannotRun);
    }

    /// A retired method (`runnable: false`) stays out even when the filters
    /// answers WOULD fit it: the row gets no verdict, exactly as without the
    /// answers — for both the preview and the inventory path.
    #[test]
    fn retired_method_stays_out_with_filters() {
        let methods = serde_json::json!([
            method_json("fx-live", &[]),
            method_json("fx-retired-fit", &[
                ("runnable", serde_json::json!(false)),
                ("disease", serde_json::json!({"scope": "group", "groups": ["lung cancer"]})),
            ]),
        ]);
        let cat = catalogue_with(methods, serde_json::json!([]));
        let answers = MethodFilters {
            disease_group: Some("lung cancer".to_string()),
            ..Default::default()
        };

        // Preview, with and without the answers.
        let with_ans = eligibility_for(
            &cat,
            &EligibilityRequest::Preview {
                preview: filter_preview(answers.clone()),
            },
        )
        .expect("valid fixture filter ids");
        let without_ans = eligibility_for(
            &cat,
            &EligibilityRequest::Preview {
                preview: filter_preview(MethodFilters::default()),
            },
        )
        .expect("ok");
        for resp in [&with_ans, &without_ans] {
            assert!(
                resp.methods.iter().all(|m| m.id != "fx-retired-fit"),
                "the retired method has no verdict in the preview: {:?}",
                resp.methods.iter().map(|m| &m.id).collect::<Vec<_>>()
            );
            assert!(resp.methods.iter().any(|m| m.id == "fx-live"), "non-vacuity");
        }
        assert_eq!(
            serde_json::to_value(&with_ans).expect("serialize"),
            serde_json::to_value(&without_ans).expect("serialize"),
            "the answers leave the retired method out exactly like their absence"
        );

        // Inventory, with and without the filters block.
        let mut inv_with = inventory_req(1, vec![], vec![]);
        inv_with.filters = Some(answers);
        let inv_without = inventory_req(1, vec![], vec![]);
        let a = eligibility_for(&cat, &EligibilityRequest::Inventory { inventory: inv_with })
            .expect("valid fixture filter ids");
        let b = eligibility_for(&cat, &EligibilityRequest::Inventory { inventory: inv_without })
            .expect("ok");
        for resp in [&a, &b] {
            assert!(
                resp.methods.iter().all(|m| m.id != "fx-retired-fit"),
                "the retired method has no verdict in the inventory: {:?}",
                resp.methods.iter().map(|m| &m.id).collect::<Vec<_>>()
            );
            assert!(resp.methods.iter().any(|m| m.id == "fx-live"), "non-vacuity");
        }
        assert_eq!(
            serde_json::to_value(&a).expect("serialize"),
            serde_json::to_value(&b).expect("serialize"),
            "the filters block leaves the retired method out exactly like its absence"
        );
    }
}
