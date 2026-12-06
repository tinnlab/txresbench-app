/**
 * txrintake — the step-3 single-marker group's pure facts
 * (single-marker-choice round 2; marker-choice-leave-out — the question
 * membership rule + the group-never-depends-on-its-own-answer rule).
 *
 * The group ("Methods that pick markers from your file") shows only when the
 * file is in, at least one method that FITS the answers has no fixed marker
 * list, takes one marker or a set number (single / multi, no list) and fewer
 * markers than the file has, and the file has more than one main marker.
 * This module computes those facts from the provider data the page already
 * holds:
 *
 * - `inventory` — the validated file inventory (`validation.inventory`):
 *   the file's main markers (companions never count) and the patients;
 * - `methods` — the runnable catalogue summaries (`GET /api/methods`);
 * - `verdicts` — the preview's per-method verdicts (the panel's live answer).
 *
 * "Fits the answers" is the panel's own classification (a method with an
 * ANSWER cause is left out; the environment fact alone is not an answer
 * cause — R2-1), so the group's `n` agrees with the panel's fit count.
 * marker-choice-leave-out: the group NEVER depends on its own answer — a
 * method whose only answer causes are the group's OWN reasons (the plan's
 * `MARKERS_LEFT_OUT` / `MARKER_RANKING_UNAVAILABLE` / `MARKER_NOT_IN_FILE`,
 * plus a plan-induced `MARKER_COUNT_UNMET` on a file that gives the method
 * at least what it takes) still counts, so n and `visible` are the same
 * under ranked / chosen / leave_out for the same file and answers, and the
 * group cannot hide itself.
 * The user's count rule: only the methods that take FEWER
 * markers than the file has are in the question — a method that takes
 * exactly the file's count fits but needs no choice, and a method that
 * needs MORE can never run on the file (it is a step-3 left-out, already
 * reading `MARKER_COUNT_UNMET`, the step-3 preview's refusal for it).
 *
 * THE SHARED DEFINITION: the n rule is the SAME as the server's
 * `marker_rank::in_marker_question` in
 * `src-app/server/src/modules/execution_engine/marker_rank.rs` (no-list
 * single/multi, declared count below the file's main-marker count,
 * companions excluded) — named in both places' comments so the two never
 * drift.
 */
import type {
  InventoryEligibilityRequest,
  MethodEligibility,
  MethodSummary,
  MarkerKind,
} from '@/api-client/types'
import { isCompanionKey, isNoFixedList } from '@/modules/txrlist/lib/markerPlan'
import {
  markerCountNeedsMoreMarkers,
  type TxrReasonParams,
} from '@/modules/txrlist/lib/format'
import { isMachineReason } from './preview'

/** One file marker the group's select offers (the file's main markers). */
export interface SingleMarkerOption {
  /** The file's marker key (the ranking / the plan's marker vocabulary). */
  key: string
  /** The marker's display name (the key when the inventory carries none). */
  name: string
  /** Patients with a value of the marker by the file check's decision day. */
  a: number
  /** Patients in the file. */
  b: number
}

/** The group's facts (what the page renders from). */
export interface SingleMarkerFacts {
  /** The group shows: file in, n ≥ 1, and more than one main marker. */
  visible: boolean
  /** The fitting no-list single/multi count ("{n} methods take fewer"). */
  n: number
  /** The file's main-marker count ("your file has {k} markers"). */
  k: number
  /** The select's markers (the file's main markers, each with its counts). */
  markers: SingleMarkerOption[]
}

/** The minimal method facts the question's rule reads (the catalogue summary
 *  on screen B; the step-4 card facts on screen E — the same n rule). */
export interface SingleMarkerMethodFacts {
  id: string
  kind: MarkerKind
  count: number
  /** The method has NO fixed marker list (`required_markers` null). */
  noFixedList: boolean
}

/** The minimal verdict facts the question's rule reads. */
export interface SingleMarkerVerdict {
  reasons: ReadonlyArray<{ code: string; params?: unknown }>
}

/** The group's OWN reason codes — the refusals the group's own options
 *  produce for the methods it asks about (`LeftOut`, a ranking error,
 *  a chosen marker not in the file). A method whose ONLY answer causes are
 *  these still counts (the group never depends on its own answer), so n and
 *  `visible` are the same under ranked / chosen / leave_out for the same
 *  file and answers. */
const GROUP_OWN_REASON_CODES: ReadonlySet<string> = new Set([
  'MARKERS_LEFT_OUT',
  'MARKER_RANKING_UNAVAILABLE',
  'MARKER_NOT_IN_FILE',
])

/**
 * The group's own answer causes of ONE method's verdict, for the counting
 * rule (marker-choice-leave-out): the three plan refusals, plus a
 * `MARKER_COUNT_UNMET` on a file that gives the method AT LEAST what it
 * takes (`file_markers >= expected` — `markerCountNeedsMoreMarkers` false).
 * Such a count-unmet can only come from a plan whose slice is shorter than
 * the method's count — the step-3 mode-only `chosen` block used to plan
 * only the chosen marker (one-marker slice) before the server's step-3
 * chosen fix, and a step-4 ranking that offers fewer than k still does:
 * with the file having enough markers, no truthful plan would make the
 * count fit for an in-question method. A genuine "the file has FEWER
 * markers than the method takes" (a `multi` 5 on a 3-marker file) is NOT
 * the group's own — that method is the step-3 count refusal, and never in
 * the question anyway.
 */
function isGroupOwnAnswerCause(
  reason: { code: string; params?: unknown },
  declared: number,
  k: number,
): boolean {
  if (GROUP_OWN_REASON_CODES.has(reason.code)) return true
  if (
    reason.code === 'MARKER_COUNT_UNMET' &&
    declared < k &&
    !markerCountNeedsMoreMarkers(reason.params as TxrReasonParams | undefined)
  ) {
    return true
  }
  return false
}

/** The file's main markers with their plan facts (companions excluded). */
export function markerOptionsOf(
  inventory: InventoryEligibilityRequest | null,
): SingleMarkerOption[] {
  if (inventory === null) return []
  return inventory.markers
    .filter(marker => !isCompanionKey(marker.key))
    .map(marker => ({
      key: marker.key,
      name: marker.display_name?.trim().length > 0 ? marker.display_name : marker.key,
      a: marker.n_patients_with_value,
      b: inventory.patients,
    }))
}

/**
 * Whether a method takes one marker or a set number of markers with no fixed
 * list (single / multi only — an `any` method takes whatever is ranked, a
 * `panel` its declared count; the group's n counts the single/multi ones).
 */
export function takesPlannedMarkerCount(method: MethodSummary): boolean {
  return isNoFixedList(method) && (method.markers.kind === 'single' || method.markers.kind === 'multi')
}

/** The declared marker count of a method (single = 1, multi = k). */
function declaredCount(kind: MarkerKind, count: number): number {
  return kind === 'single' ? 1 : count
}

/**
 * The group's facts. `verdicts` is the preview's per-method answer by id
 * (the panel's `methods` map); a summary the preview does not know is not a
 * method that fits. `null` inventory (no checked file) → not visible.
 *
 * The n rule (THE SHARED DEFINITION — the server's
 * `marker_rank::in_marker_question`): only a no-list single/multi method
 * taking FEWER markers than the file has is in the question; a method whose
 * only answer causes are the group's own still counts (the group never
 * depends on its own answer).
 */
export function singleMarkerFacts(
  inventory: InventoryEligibilityRequest | null,
  methods: ReadonlyArray<SingleMarkerMethodFacts>,
  verdicts: ReadonlyMap<string, SingleMarkerVerdict>,
): SingleMarkerFacts {
  const markers = markerOptionsOf(inventory)
  // The file's main-marker count (the question's "your file has {k}").
  const k = markers.length
  let n = 0
  for (const method of methods) {
    if (!method.noFixedList || (method.kind !== 'single' && method.kind !== 'multi')) continue
    const verdict = verdicts.get(method.id)
    if (verdict === undefined) continue
    // The user's rule: only a method that takes FEWER markers than the file
    // has is in the question (its choice is what the group asks). Exactly
    // the file's count fits without a choice; more can never run on it —
    // that method is the step-3 left-out, not a count in this group.
    const declared = declaredCount(method.kind, method.count)
    if (declared >= k) continue
    // "Fits the answers": a machine reason is a deployment fact, never an
    // answer cause (a machine-only method fits — R2-1); a group-own reason
    // (marker-choice-leave-out) still counts — n and visible are the same
    // under all three options for the same file and answers.
    const answered = verdict.reasons.some(
      reason => !isMachineReason(reason.code) && !isGroupOwnAnswerCause(reason, declared, k),
    )
    if (answered) continue
    n += 1
  }
  return {
    visible: inventory !== null && markers.length > 1 && n > 0,
    n,
    k,
    markers,
  }
}

/**
 * The group's question (the brief's bytes): "Your file has {k} markers, but
 * {n} methods take fewer. Which markers should they use?" — at n = 1 the
 * singular "it" replaces "they" and the sentence says "1 method takes fewer".
 */
export function singleMarkerQuestion(facts: SingleMarkerFacts): string {
  if (facts.n === 1) {
    return `Your file has ${facts.k} markers, but 1 method takes fewer. Which markers should it use?`
  }
  return `Your file has ${facts.k} markers, but ${facts.n} methods take fewer. Which markers should they use?`
}
