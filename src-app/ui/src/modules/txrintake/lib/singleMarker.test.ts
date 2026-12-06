/**
 * single-marker-choice round 2 — the step-3 group's pure facts
 * (`txrintake/lib/singleMarker.ts`): shown/hidden, the n/k counts, the
 * select's marker options and the question sentence's two wordings.
 */
import { describe, expect, it } from 'vitest'
import type {
  InventoryEligibilityRequest,
  InventoryMarker,
  MethodEligibility,
  MethodSummary,
} from '@/api-client/types'
import { isNoFixedList } from '@/modules/txrlist/lib/markerPlan'
import {
  markerOptionsOf,
  singleMarkerFacts,
  singleMarkerQuestion,
  type SingleMarkerMethodFacts,
} from './singleMarker'

function marker(key: string, over: Partial<InventoryMarker> = {}): InventoryMarker {
  return {
    key,
    display_name: key,
    has_detection_companion: false,
    is_detection_call: false,
    n_patients_with_baseline: 0,
    n_patients_with_ontreatment: 0,
    n_patients_with_value: 9,
    standard_ids: [],
    unit_family: 'concentration_mass',
    ...over,
  }
}

function inventory(markers: InventoryMarker[], patients = 10): InventoryEligibilityRequest {
  return {
    patients,
    decision_day: 56,
    baseline_max_day: 0,
    markers,
    covariates: [],
  }
}

function method(
  id: string,
  kind: 'single' | 'multi' | 'any' | 'panel',
  count = 1,
  required: unknown = null,
): MethodSummary {
  return {
    id,
    title: id,
    container: true,
    covariates: 'none',
    disease: { scope: 'any-solid-tumour', groups: [] },
    treatment: { classes: ['chemotherapy'], confidence: 'stated' },
    embeds_training_data: false,
    frozen_model: false,
    group: 'static-risk',
    group_label: 'Static risk',
    journal: 'J. Methods',
    language: 'R',
    marker_groups_required: [],
    markers: { kind, count },
    min_draws: 1,
    needs_baseline: true,
    needs_detection_call: false,
    paper_doi: '10.1000/example',
    runnable: true,
    spec_status: 'stable',
    summary: `Summary of ${id}.`,
    tasks: ['static-risk'],
    timing: { base_seconds_per_fold: 1, benchmarked_units: 1, quality: 'measured' },
    uses_history: 'landmark',
    year: 2020,
    required_markers: required,
  } as unknown as MethodSummary
}

function verdict(id: string, code: string | null = null): MethodEligibility {
  return {
    id,
    status: 'can_run',
    reasons: code === null ? [] : [{ code }],
    coverage: { eligible: 1, total: 1, fraction: 1 },
    min_draws: { required: 1, met: 1, unmet_patients: 0 },
    missing_markers: [],
    missing_groups: [],
    estimated_seconds: 0,
    estimate_quality: 'estimate',
  } as unknown as MethodEligibility
}

function mapOf(methods: MethodEligibility[]): Map<string, MethodEligibility> {
  return new Map(methods.map(m => [m.id, m]))
}

/** The question's minimal method facts (the catalogue summary's facts). */
function factsOf(method: MethodSummary): SingleMarkerMethodFacts {
  return {
    id: method.id,
    kind: method.markers.kind,
    count: method.markers.count,
    noFixedList: isNoFixedList(method),
  }
}

describe('markerOptionsOf', () => {
  it('lists the file main markers with their value counts; companions are never candidates', () => {
    const inv = inventory([
      marker('M3'),
      marker('M1__detected'),
      marker('M1', { display_name: 'CA-125', n_patients_with_value: 7 }),
    ])
    expect(markerOptionsOf(inv)).toEqual([
      { key: 'M3', name: 'M3', a: 9, b: 10 },
      { key: 'M1', name: 'CA-125', a: 7, b: 10 },
    ])
    expect(markerOptionsOf(null)).toEqual([])
  })
})

describe('singleMarkerFacts', () => {
  it('shows only when the file is in, a fitting single/multi no-list method exists, and the file has more than one main marker', () => {
    const inv = inventory([marker('M1'), marker('M2')])
    const single = method('one', 'single')
    // File in, one fitting no-list single, two main markers: visible.
    expect(singleMarkerFacts(inv, [factsOf(single)], mapOf([verdict('one')]))).toMatchObject({
      visible: true,
      n: 1,
      k: 2,
    })
    // No file: hidden.
    expect(singleMarkerFacts(null, [factsOf(single)], mapOf([verdict('one')]))).toMatchObject({
      visible: false,
    })
    // One main marker only: hidden.
    expect(
      singleMarkerFacts(inventory([marker('M1')]), [factsOf(single)], mapOf([verdict('one')])),
    ).toMatchObject({ visible: false })
    // No fitting method: hidden (the answer excludes it).
    expect(singleMarkerFacts(inv, [factsOf(single)], mapOf([verdict('one', 'DISEASE_NOT_MATCHED')]))).toMatchObject({
      visible: false,
      n: 0,
    })
    // An env-only cannot_run method FITS the answers (no answer cause): it counts.
    const envOnly: MethodEligibility = {
      ...verdict('one'),
      status: 'cannot_run',
      reasons: [{ code: 'ENV_IMAGE_MISSING' }],
    }
    expect(singleMarkerFacts(inv, [factsOf(single)], mapOf([envOnly]))).toMatchObject({ visible: true, n: 1 })
    // A fixed-list single and any/panel no-list methods are NOT the group's n.
    const fixed = method('fixed', 'single', 1, {
      list_source: 'x',
      markers: [],
      match: 'all',
      min_fraction: 0,
    })
    const anyNoList = method('any', 'any')
    expect(singleMarkerFacts(inv, [factsOf(fixed), factsOf(anyNoList)], mapOf([verdict('fixed'), verdict('any')]))).toMatchObject(
      { visible: false, n: 0 },
    )
  })

  it('counts single and multi no-list methods together', () => {
    const inv = inventory([marker('M1'), marker('M2'), marker('M3')])
    const facts = singleMarkerFacts(
      inv,
      [factsOf(method('s', 'single')), factsOf(method('m', 'multi', 2))],
      mapOf([verdict('s'), verdict('m')]),
    )
    expect(facts).toMatchObject({ n: 2 })
    expect(singleMarkerFacts(inv, [factsOf(method('m', 'multi', 2))], mapOf([verdict('m')]))).toMatchObject({
      n: 1,
    })
  })

  it('counts only the methods that take FEWER markers than the file has', () => {
    const inv = inventory([marker('M1'), marker('M2'), marker('M3')])
    const single = method('s', 'single')
    const two = method('two', 'multi', 2)
    // Single and multi 2 take fewer than the file's 3 markers → counted.
    expect(
      singleMarkerFacts(inv, [factsOf(single), factsOf(two)], mapOf([verdict('s'), verdict('two')])),
    ).toMatchObject({ visible: true, n: 2, k: 3 })
    // multi 3 takes exactly the file's count: it fits, but needs no choice.
    expect(singleMarkerFacts(inv, [factsOf(method('three', 'multi', 3))], mapOf([verdict('three')]))).toMatchObject({
      visible: false,
      n: 0,
    })
    // A multi 2 on a file with exactly two markers is not counted either.
    expect(
      singleMarkerFacts(
        inventory([marker('M1'), marker('M2')]),
        [factsOf(two)],
        mapOf([verdict('two')]),
      ),
    ).toMatchObject({ visible: false, n: 0 })
    // multi 5 needs MORE markers than the file has: the step-3 preview
    // refuses it (MARKER_COUNT_UNMET — an answer cause, so it is left out),
    // and it is never in the question's count.
    const five: MethodEligibility = {
      ...verdict('five'),
      status: 'cannot_run',
      reasons: [
        {
          code: 'MARKER_COUNT_UNMET',
          params: { expected: 5, found: 3, markers: ['M1', 'M2', 'M3'] },
        },
      ],
    }
    expect(singleMarkerFacts(inv, [factsOf(method('five', 'multi', 5))], mapOf([five]))).toMatchObject({
      visible: false,
      n: 0,
    })
  })

  it('marker-choice-leave-out: the group never depends on its own answer — same n and visible under ranked / chosen / leave_out verdicts', () => {
    const inv = inventory([marker('M1'), marker('M2'), marker('M3')])
    const single = factsOf(method('s', 'single'))
    // ranked and chosen give the method no refusal; leave_out gives the
    // question's own refusal — all three still count (n and visible are the
    // same under every option for the same file and answers).
    expect(
      singleMarkerFacts(inv, [single], new Map([['s', { reasons: [] }]])),
    ).toMatchObject({ visible: true, n: 1 })
    expect(
      singleMarkerFacts(
        inv,
        [single],
        new Map([['s', { reasons: [{ code: 'MARKERS_LEFT_OUT' }] }]]),
      ),
    ).toMatchObject({ visible: true, n: 1 })
    // The plan's ranking error and a chosen marker the file lacks are the
    // group's own reasons too.
    expect(
      singleMarkerFacts(
        inv,
        [single],
        new Map([['s', { reasons: [{ code: 'MARKER_RANKING_UNAVAILABLE' }] }]]),
      ),
    ).toMatchObject({ visible: true, n: 1 })
    expect(
      singleMarkerFacts(
        inv,
        [single],
        new Map([['s', { reasons: [{ code: 'MARKER_NOT_IN_FILE' }] }]]),
      ),
    ).toMatchObject({ visible: true, n: 1 })
    // A genuine answer cause still excludes the method from n.
    expect(
      singleMarkerFacts(
        inv,
        [single],
        new Map([['s', { reasons: [{ code: 'DISEASE_NOT_MATCHED' }] }]]),
      ),
    ).toMatchObject({ visible: false, n: 0 })
    // A machine-only verdict is not an answer cause (R2-1): it counts.
    expect(
      singleMarkerFacts(
        inv,
        [single],
        new Map([['s', { reasons: [{ code: 'ENV_IMAGE_MISSING' }] }]]),
      ),
    ).toMatchObject({ visible: true, n: 1 })
  })

  it('marker-choice-leave-out: a plan-induced count-unmet on a file that gives enough still counts; a genuine needs-more never does', () => {
    const inv = inventory([marker('M1'), marker('M2'), marker('M3')])
    const multi2 = factsOf(method('m', 'multi', 2))
    // A plan slice shorter than the count on a file that gives enough — the
    // step-3 mode-only chosen block with no ranking facts used to plan just
    // the chosen marker (file_markers 3 >= expected 2) before the server's
    // step-3 chosen fix; a step-4 ranking offering fewer than k still can.
    // Only the plan can do that for an in-question method, so it is the
    // group's own reason and still counts.
    expect(
      singleMarkerFacts(
        inv,
        [multi2],
        new Map([
          [
            'm',
            {
              reasons: [
                { code: 'MARKER_COUNT_UNMET', params: { expected: 2, found: 1, file_markers: 3 } },
              ],
            },
          ],
        ]),
      ),
    ).toMatchObject({ visible: true, n: 1 })
    // A genuine "needs MORE markers than the file has" is never the group's
    // own (and the method is not in the question anyway): not counted.
    const multi5 = factsOf(method('m5', 'multi', 5))
    expect(
      singleMarkerFacts(
        inv,
        [multi5],
        new Map([
          [
            'm5',
            {
              reasons: [
                {
                  code: 'MARKER_COUNT_UNMET',
                  params: { expected: 5, found: 3, file_markers: 3 },
                },
              ],
            },
          ],
        ]),
      ),
    ).toMatchObject({ visible: false, n: 0 })
  })
})

describe('singleMarkerQuestion', () => {
  it('spells the n = 1 sentence with k = 3: the one method takes fewer', () => {
    expect(singleMarkerQuestion({ visible: true, n: 1, k: 3, markers: [] })).toBe(
      'Your file has 3 markers, but 1 method takes fewer. Which markers should it use?',
    )
  })

  it('spells the n > 1 sentence for n = 3 with k = 3', () => {
    expect(singleMarkerQuestion({ visible: true, n: 3, k: 3, markers: [] })).toBe(
      'Your file has 3 markers, but 3 methods take fewer. Which markers should they use?',
    )
  })

  it('spells the n = 2 sentence with k = 3', () => {
    expect(singleMarkerQuestion({ visible: true, n: 2, k: 3, markers: [] })).toBe(
      'Your file has 3 markers, but 2 methods take fewer. Which markers should they use?',
    )
  })
})
