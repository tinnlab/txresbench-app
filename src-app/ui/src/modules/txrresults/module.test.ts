/**
 * TEST-UR-13 — txrresults module shape + the PROV-UR-1 route surface
 * (INV-2, INV-4, INV-5; ITEM-1), plus the reconcile-growth TEST-UR-11 rows
 * that also belong to ITEM-1 (the path builders + the reserved
 * `compare`/`methods` segments — the main-enumeration and growth-block
 * numbering collision is recorded in the node's DRIFT-1 ledger).
 *
 * The module is a framework module: auto-discovered by the loader glob in
 * `modules/loader.ts` (`import.meta.glob` over module.tsx files in the
 * modules tree), registering exactly the three run routes under the shell
 * layout, with NO eager store, NO slot, NO component and NO permission
 * predicate (the results store registers whole-store-lazy in its own file,
 * the `DatasetDetail` precedent — `stores: []`). The no-edits assertions
 * below run over the item's own delta (the working tree against HEAD while
 * uncommitted; the tip commit's file set when committed): the plan's
 * no-go list (DEC-16) — no generated client, no OpenAPI, no guard/script,
 * no package.json line, no txrshell edit, no loader edit, no server path.
 * The status-word / design-example-number / study-literal scans cover the
 * module's own `.ts`/`.tsx` files (INV-4/5) — the item's copy carries the
 * boards' words, never the boards' numbers.
 */
import { execFileSync } from 'node:child_process'
import { readdirSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import path from 'node:path'
import { describe, expect, it } from 'vitest'
import type { AppModule } from '@txresbench/framework/module-system/types'
import txrResultsModule from './module'
import { TxrLayoutDef } from '../txrshell/module'
import { compareResultsPath, methodResultsPath, resultsPath } from './index'

type RouteEntry = {
  path?: string
  requiresAuth?: boolean
  layout?: unknown
  permission?: unknown
}

function routesOf(module: unknown): RouteEntry[] {
  return (module as AppModule & { routes?: RouteEntry[] }).routes ?? []
}

const MODULE_DIR = fileURLToPath(new URL('.', import.meta.url))

/**
 * The file set DELIVERED BY THIS ITEM, in either of the two states it is
 * verified in. Uncommitted (the item's own verification run): the working
 * tree against HEAD. Committed (the branch gate): the tip commit's own diff
 * — the item commit or its report record commit, both of which are this
 * item's file set. The item base is HEAD, not `main` (main is the untouched
 * epic integration base; see DRIFT-1).
 */
function itemDelta(): string[] {
  // The tests run from `src-app/ui`, and git prints STATUS/LS-FILES paths
  // relative to the working directory while DIFF paths are repo-root
  // relative — so the three sources must be read from the ROOT with `-C`,
  // otherwise an untracked file (qa-fixes ITEM-7's new files) would be
  // reported on the wrong base and the no-edit pins would misfire
  // (`src-app/ui/scripts/…` arriving as `scripts/…`). The txrhelp sweep's
  // convention.
  const root = execFileSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' }).trim()
  const git = (args: string[]): string[] => {
    try {
      return execFileSync('git', ['-C', root, ...args], { encoding: 'utf8' })
        .split('\n')
        .filter(Boolean)
    } catch {
      return []
    }
  }
  if (git(['status', '--porcelain']).length > 0) {
    return [
      ...new Set([
        ...git(['diff', '--name-only', 'HEAD']),
        ...git(['diff', '--name-only', '--cached']),
        ...git(['ls-files', '--others', '--exclude-standard']),
      ]),
    ].sort()
  }
  return git(['show', '--name-only', '--format=', 'HEAD']).sort()
}

/** Every `.ts`/`.tsx` file under the module dir (the publish surface of the module). */
function ownSourceFiles(dir: string): string[] {
  const out: string[] = []
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      out.push(...ownSourceFiles(p))
    } else if (/\.tsx?$/.test(entry.name)) {
      out.push(p)
    }
  }
  return out
}

const ROUTES = '/analysis/:runId/results'

describe('txrresults module (TEST-UR-13)', () => {
  it('registers as a framework module with the planned metadata', () => {
    expect(txrResultsModule.metadata).toEqual({
      name: 'txrresults',
      version: '1.0.0',
      description:
        'TxResBench results — patient × method heatmap (G) and one-method detail (H)',
    })
  })

  it('owns exactly the three run routes, each guarded under the shell layout', () => {
    const routes = routesOf(txrResultsModule)
    expect(routes.map(r => r.path)).toEqual([
      `${ROUTES}`,
      `${ROUTES}/compare`,
      `${ROUTES}/methods/:methodId`,
    ])
    for (const route of routes) {
      expect(route.requiresAuth).toBe(true)
      expect(route.layout).toBe(TxrLayoutDef)
      expect(route.permission).toBeUndefined()
    }
  })

  it('registers an empty store list (the store is whole-store-lazy) and no slot, component or predicate', () => {
    // `stores: []` per PROV-UR-1: the results store registers with
    // `registerLazyStore` in its own file (the `DatasetDetail` precedent),
    // so the module declares no eager store and no other registration.
    expect(txrResultsModule.registerStores?.()).toEqual([])
    expect(
      (txrResultsModule as AppModule & { registerComponents?: unknown }).registerComponents,
    ).toBeUndefined()
    expect(
      (txrResultsModule as AppModule & { registerSlots?: unknown }).registerSlots,
    ).toBeUndefined()
    expect((txrResultsModule as unknown as Record<string, unknown>).shouldLoad).toBeUndefined()
    expect(txrResultsModule.initialize).toBeUndefined()
    expect(txrResultsModule.cleanup).toBeUndefined()
    const source = readFileSync(fileURLToPath(new URL('./module.tsx', import.meta.url)), 'utf8')
    expect(source).not.toContain("import('./stores/")
    expect(source).not.toContain("from './stores/")
  })

  it('declares exactly the router and the shell as framework dependencies', () => {
    expect(txrResultsModule.registerDependencies?.()).toEqual(['router', 'txrshell'])
  })

  it('is picked up by the loader auto-discovery glob', () => {
    const files = import.meta.glob('./**/module.tsx', { eager: true }) as Record<
      string,
      { default: unknown }
    >
    expect(Object.keys(files)).toContain('./module.tsx')
    expect(files['./module.tsx'].default).toBe(txrResultsModule)
  })

  it('routes the two lazy pages the module declares', () => {
    const source = readFileSync(fileURLToPath(new URL('./module.tsx', import.meta.url)), 'utf8')
    expect(source).toContain('lazyWithPreload')
    expect(source).toContain("import('./pages/ResultsPage')")
    expect(source).toContain("import('./pages/MethodResultsPage')")
  })

  it('does not change the generated client, the openapi, the guards, the shell or the loader (DEC-16)', () => {
    const touched = itemDelta()
    // The qa-fixes ITEM-2 client surface (its DRIFT-1): the regenerated
    // `types.ts` (the new `ENV_IMAGE_MISSING` reason code + the
    // `total_no_env`/`cpus` eligibility+estimate fields) and the
    // regenerated `openapi.json` — the ONLY two generated files this item
    // moves; the pins stay strict for anything else under either prefix.
    // The qa-fixes3 ITEM-3 client surface (its DRIFT-1): the regenerated
    // `apiEndpoints.ts` carries the new `Models.exampleSet` route.
    expect(
      touched.filter(
        p =>
          p.startsWith('src-app/ui/src/api-client/') &&
          p !== 'src-app/ui/src/api-client/types.ts' &&
          p !== 'src-app/ui/src/api-client/apiEndpoints.ts' &&
          // ITEM-4 (its DRIFT-1): the api-client was
          // regenerated wholesale after the OpenAPI regen dropped the
          // removed surface; the three remaining client files moved
          // with it.
          p !== 'src-app/ui/src/api-client/index.ts' &&
          p !== 'src-app/ui/src/api-client/permissionDescriptions.ts' &&
          p !== 'src-app/ui/src/api-client/permissions.ts',
      ),
    ).toEqual([])
    expect(
      touched.filter(
        p => p.startsWith('src-app/ui/openapi/') && p !== 'src-app/ui/openapi/openapi.json',
      ),
    ).toEqual([])
        // The qa-fixes ITEM-6 scripts half (its DRIFT-1): the input converter's
    // F8 unit fix (scripts/dev-registry/make-real-inputs.py + its new test)
    // and the file-validator generator's F6 example rounding
    // (scripts/file-validator/gen_material.py + the regenerated fixture
    // expected example bytes). Nothing else under scripts/ moves.
    expect(
      touched.filter(
        p =>
          p.startsWith('scripts/') &&
          p !== 'scripts/dev-registry/make-real-inputs.py' &&
          p !== 'scripts/dev-registry/make_real_inputs.test.py' &&
          // qa-fixes3 ITEM-5 (the e2e-real --example mode): the driver's
          // three-flow extension + its unit test (scripts/dev-registry/
          // e2e-real.py + e2e_real.test.py).
          p !== 'scripts/dev-registry/e2e-real.py' &&
          p !== 'scripts/dev-registry/e2e_real.test.py' &&
          p !== 'scripts/file-validator/gen_material.py' &&
          p !== 'scripts/file-validator/fixtures/expected/examples/patients.csv' &&
          p !== 'scripts/file-validator/fixtures/expected/examples/measurements.csv' &&
          p !== 'scripts/file-validator/gen_help_catalog.sh' &&
          // qa-fixes3 ITEM-1 (the catalogue's human-name fields): the
          // catalogue generator's title/summary/paper_title derivation +
          // the regenerated fixture-mode expected bytes.
          p !== 'scripts/method-catalogue/gen_method_catalogue.py' &&
          p !== 'scripts/method-catalogue/fixtures/expected-catalogue.json' &&
          // qa-fixes3 ITEM-3 (the example family, its DRIFT-1): the
          // generator's rewrite, the regenerated fixture expected bytes
          // (incl. the new predict file) and the allowlist's doi.org
          // entry (the ITEM-1 paper link the guard flagged).
          p !== 'scripts/file-validator/fixtures/expected/examples/predict-measurements.csv' &&
          p !== 'scripts/file-validator/fixtures/expected/templates/patients.csv' &&
          p !== 'scripts/network-allowlist.txt'
      ),
    ).toEqual([])
    // qa-fixes ITEM-7 (X1): the built-CSS url check — one script file
    // (`scripts/check-built-css-urls.mjs`, wired into the vite
    // closeBundle), sanctioned verbatim with the fonts fix.
    expect(touched.filter(p => p.startsWith('src-app/ui/scripts/') &&
          p !== 'src-app/ui/scripts/check-built-css-urls.mjs')).toEqual([])
    expect(touched.filter(p => p === 'src-app/ui/package.json')).toEqual([])
    // TWO shell exceptions. (i) The sanctioned `/models` route handoff of
    // the `feat/ui-models` item (recorded in its DRIFT-1 #8): the
    // `txrmodels` module takes over the shell's `/models` scaffold route —
    // the route block is removed from `txrshell/module.tsx` with the
    // handoff comment. (ii) The qa-fixes ITEM-4 RES-09 fix: the layout's
    // `<main>` around every module's page becomes a `<div>` (the routes
    // inside each already render their own `<main>` — the nested landmark
    // named no ASI for screen readers); the four `txrintake` pages carry
    // the `role="main"` on their own container instead. Nothing else in
    // the shell moves.
    expect(
      touched.filter(
        p =>
          p.startsWith('src-app/ui/src/modules/txrshell/') &&
          p !== 'src-app/ui/src/modules/txrshell/module.tsx' &&
          p !== 'src-app/ui/src/modules/txrshell/pages/ShellPage.tsx' &&
          p !== 'src-app/ui/src/modules/txrshell/TxrLayout.tsx' &&
          p !== 'src-app/ui/src/modules/txrshell/TxrLayout.test.tsx' &&
          p !== 'src-app/ui/src/modules/txrshell/gallery.tsx' &&
          // qa-fixes2 ITEM-1 (the theme switch): the new toggle component + its unit test.
          p !== 'src-app/ui/src/modules/txrshell/TxrThemeToggle.tsx' &&
          p !== 'src-app/ui/src/modules/txrshell/TxrThemeToggle.test.tsx' &&
          // qa-fixes2 ITEM-2 (the location-neutral copy guard): its test file
          // + allow-list, the item's own new txrshell files.
          p !== 'src-app/ui/src/modules/txrshell/lib/copyGuard.test.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/copyGuard.allowlist.json' &&
          // qa-fixes2 ITEM-4 (global + shell): the title hook + its unit
          // test, the not-found screen + its unit test, the TxrLayout
          // brand-link class (the header ring unification's hook) and the
          // shell's catch-all route (module.tsx is sanctioned above).
          p !== 'src-app/ui/src/modules/txrshell/lib/document-title.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/document-title.test.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/pages/NotFoundPage.tsx' &&
                    // app-shell ITEM-1 (its DRIFT-1): the shell's layout primitives —
          // the components dir + the two new lib modules (the rewritten
          // TxrLayout/TxrThemeToggle/gallery files are the entries above).
          !p.startsWith('src-app/ui/src/modules/txrshell/components/') &&
          p !== 'src-app/ui/src/modules/txrshell/lib/shellMode.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/shellMode.test.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/scrollCache.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/scrollCache.test.ts' &&
          // qa-fixes4 ITEM-2 (its DRIFT-1): the ONE shared truthful
          // run-status vocabulary — `txrshell/lib/runStatus.ts` + its unit
          // test (the K chip and the G/H header speak the same words; a
          // txrhistory import back would close a module cycle — the
          // resident precedent is ITEM-1's safeText in the shell).
          p !== 'src-app/ui/src/modules/txrshell/lib/runStatus.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/runStatus.test.ts' &&
          // qa-fixes4 ITEM-6 (results-r3 R2-10 rest): the ONE start-up
          // noise predicate — `txrshell/lib/logNoise.ts` + its unit test
          // (the log dialog hides the same setlocale lines the running
          // panel hides; a txrrun import back would close a module cycle —
          // the runStatus precedent).
          p !== 'src-app/ui/src/modules/txrshell/lib/logNoise.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/logNoise.test.ts' &&
          // predict-card-merge (its DRIFT-1): the predict path's ONE shared
          // step vocabulary — `txrshell/lib/flowSteps.ts` (+ its test) gains
          // the `choose-models` step of the merged model list.
          p !== 'src-app/ui/src/modules/txrshell/lib/flowSteps.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/flowSteps.test.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/pages/NotFoundPage.test.tsx' ,

      ),
    ).toEqual([])
    expect(touched.filter(p => p === 'src-app/ui/src/modules/loader.ts')).toEqual([])
    // The whole server half of the qa-fixes ITEM-2 delta (its DRIFT-1):
    // the method_catalogue eligibility/estimate/routes/types rework
    // (CM-1/CM-6/CM-7), the execution_engine environment-classify detail,
    // the model_store + pretrained reason-code vocabulary growth and the
    // method_catalogue API test, plus the execution_engine types/README + the
    // integration tests whose ENV_UNKNOWN pins the one-vocabulary change
    // reclassifies (DRIFT-1 ITEM-2 #2) — pinned verbatim; anything else under
    // `src-app/server/` still fails.
    // The qa-fixes ITEM-4 server half (its DRIFT-1): the predictions
    // response grows the per-column `label` (the saved model's name for a
    // reuse run) and resolves its group label through that name — the
    // execution_engine `types.rs` (again, ITEM-2's file) + `routes.rs`.
    // Nothing else under `src-app/server/` moves.
    // The qa-fixes ITEM-5 server half (its DRIFT-1): ModelSummary grows
    // the `marker_kind` fact (model_store types.rs + store.rs) — the J
    // "any marker" subline for the catalogue-`any` rows (RES-19) — and the
    // A04 unit note stops quoting a blank canonical unit
    // (file_validator/units.rs, RES-24). Nothing else moves.
    // The qa-fixes ITEM-6 server half (its DRIFT-1): the patients summary
    // grows the `primary_outcome_events` fact (file_validator types.rs +
    // validate.rs — the board's "N progressions or deaths" is the EVENTS
    // count, never with_primary_outcome; F1) and the A04 "no unit-family
    // agreement" wording reads plainly (units.rs again, F5e).
    // The qa-fixes2 ITEM-6 server half (its DRIFT-1): the R2-3 measured-time
    // calibration — the timing-samples migration + the repository
    // record/read, the method_catalogue calibration module, and the
    // estimate/eligibility/routes/orchestrator calibration wiring (the plan's
    // own "server side" wording), plus the method_catalogue module
    // registration.
    expect(
      touched.filter(
        p =>
          p.startsWith('src-app/server/') &&
          p !== 'src-app/server/src/modules/method_catalogue/types.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/eligibility.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/estimate.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/routes.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/mod.rs' &&
          // qa-fixes3 ITEM-1 (the catalogue's human-name fields): the
          // `Method`/`MethodSummary` serialization pins + the integration
          // fixtures carrying the three new required fields.
          p !== 'src-app/server/src/modules/method_catalogue/catalogue.rs' &&
          p !== 'src-app/server/tests/method_catalogue/catalogue_hygiene_test.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/calibration.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/orchestrator.rs' &&
          // bug-download-messages (its DRIFT-1): the env-download message
          // fixes — the app log lines + percent clamp in method_env.rs and
          // the reason sanitiser's plain-at-source test (err_sanitiser.rs;
          // envimage.rs and orchestrator.rs are pinned above).
          p !== 'src-app/server/src/modules/sandbox/method_env.rs' &&
          p !== 'src-app/server/src/modules/err_sanitiser.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/repository.rs' &&
          p !==
            'src-app/server/src/modules/execution_engine/migrations/202610260011_txr_timing_samples.sql' &&
          // crosschecked-chances: the timing-sample `crosschecked` column (migration + sqlite chain pins) and the calibration sample tag.
          p !== 'src-app/server/src/modules/execution_engine/migrations/202611260001_txr_timing_samples_crosschecked.sql' &&
          p !== 'src-app/server/src/modules/model_store/types.rs' &&
          p !== 'src-app/server/src/modules/pretrained_catalogue/types.rs' &&
          // fix/wsl-methods-cannot-run (its DRIFT-1): sandbox/config.rs gains
          // `methods_cannot_run_here`, the runner check the method list uses.
          p !== 'src-app/server/src/modules/sandbox/config.rs' &&
          // many-core-threads: the method process's thread caps and CPU pinning (sandbox env list, spawn, lease)
          p !== 'src-app/server/src/modules/sandbox/cpu_pin.rs' &&
          p !== 'src-app/server/src/modules/sandbox/sandbox.rs' &&
          p !== 'src-app/server/src/modules/sandbox/service.rs' &&
          p !== 'src-app/server/src/modules/sandbox/stack.rs' &&
          p !== 'src-app/server/tests/method_catalogue/api_test.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/types.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/routes.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/README.md' &&
          p !== 'src-app/server/tests/execution_engine/api_test.rs' &&
          p !== 'src-app/server/tests/execution_engine/bundle_test.rs' &&
          p !== 'src-app/server/tests/history_store/mod.rs' &&
          p !== 'src-app/server/src/modules/model_store/store.rs' &&
          p !== 'src-app/server/src/modules/file_validator/types.rs' &&
          p !== 'src-app/server/src/modules/file_validator/validate.rs' &&
          p !== 'src-app/server/src/modules/file_validator/units.rs' &&
          p !== 'src-app/server/src/modules/file_validator/rules.rs' &&
          p !== 'src-app/server/src/modules/file_validator/mod.rs' &&
          p !== 'src-app/server/src/modules/file_validator/catalog.rs' &&
          p !== 'src-app/server/tests/file_validator/rules_test.rs' &&
          p !== 'src-app/server/tests/model_store/api_test.rs' &&
          // qa-fixes3 ITEM-3 (the example data + the example saved set,
          // its DRIFT-1): the file_validator example endpoint's third kind
          // (assets/routes/README + the pinned material tests), the shared
          // engine run-runtime seam, the model_store example-set module
          // (state machine + migration + routes/types/repository + the
          // integration suite) and the regenerated api-test pins.
          p !== 'src-app/server/src/modules/execution_engine/mod.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/runtime.rs' &&
          p !== 'src-app/server/src/modules/file_validator/README.md' &&
          p !== 'src-app/server/src/modules/file_validator/assets.rs' &&
          p !== 'src-app/server/src/modules/file_validator/routes.rs' &&
          p !== 'src-app/server/src/modules/model_store/README.md' &&
          p !== 'src-app/server/src/modules/model_store/example.rs' &&
          p !== 'src-app/server/src/modules/model_store/migrations/202610270001_txr_example_set.sql' &&
          p !== 'src-app/server/src/modules/model_store/mod.rs' &&
          p !== 'src-app/server/src/modules/model_store/repository.rs' &&
          p !== 'src-app/server/src/modules/model_store/routes.rs' &&
          p !== 'src-app/server/tests/file_validator/api_test.rs' &&
          p !== 'src-app/server/tests/file_validator/material_test.rs' &&
          p !== 'src-app/server/tests/model_store/example_test.rs' &&
          p !== 'src-app/server/tests/model_store/mod.rs' &&
          // qa-fixes2 ITEM-7 (R2-04): the K row's `predicted` doc grows
          // the distinct-patient meaning — history_store/types.rs.
          p !== 'src-app/server/src/modules/history_store/types.rs' &&
          // qa-fixes4 ITEM-2 (its DRIFT-1): the history list item carries the
          // engine's OWN per-state counts (TxrHistoryItem.counts, assembled
          // from txr_runs.counts — history_store/repository.rs;
          // history_store/types.rs above) and the Stop-all shape's stopped/
          // skipped rows come from the execution_engine run record
          // (execution_engine/repository.rs — the RunRow counts pick).
          // single-marker-choice (rounds 1a/1b/2, its DRIFT-1): the marker-plan server half — the ranking module, the run records + migration, the eligibility/preview/model reuse + the generation fixtures — plus the regenerated frontend-action manifest (server/mcp).
          p !== 'src-app/server/src/modules/demo/allowlist.rs' &&
          p !== 'src-app/server/src/modules/demo/eligibility.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/bundle.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/envimage.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/marker_rank.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/migrations/202611240001_txr_run_methods_markers_used.sql' &&
          p !== 'src-app/server/src/modules/model_store/eligibility.rs' &&
          p !== 'src-app/server/src/modules/pretrained_catalogue/eligibility.rs' &&
          p !== 'src-app/server/tests/execution_engine/covariates_test.rs' &&
          p !== 'src-app/server/tests/execution_engine/mod.rs' &&
          !p.startsWith('src-app/server/tests/fixtures/') &&
          p !== 'src-app/server/tests/sqlite/apply_chain.rs' &&
          p !== 'src-app/server/tests/sqlite/final_layout.rs' &&
          p !== 'src-app/server/src/modules/mcp/frontend-actions.json' &&
          // predict-card-merge (its DRIFT-1): the committed-context pin's
          // own test — `frontend_catalog.rs` (the manifest above supplies
          // the merged list's two actions).
          p !== 'src-app/server/src/modules/mcp/frontend_catalog.rs' &&
          p !== 'src-app/server/src/modules/history_store/repository.rs' &&
          // The methods' own results (native results under the chances):
          // the engine records each finished method's own score + yes/no
          // call beside its chance column (`native.csv`, predictions.rs) and
          // the predictions answer / CSV carry them (routes.rs + types.rs,
          // sanctioned above; the regenerated client + openapi likewise);
          // the demo replay test pins that a replay has none recorded.
          p !== 'src-app/server/src/modules/execution_engine/predictions.rs' &&
          p !== 'src-app/server/src/modules/demo/replay.rs' &&
          // session-token-renewal: the local session's access token is NOT
          // permanent — the OpenAPI description (localsession/mod.rs) and the
          // renewal integration test (tests/auth/mod.rs) move with the item.
          p !== 'src-app/server/src/modules/localsession/mod.rs' &&
          p !== 'src-app/server/tests/auth/mod.rs' &&
          // bug-run-request-size (its DRIFT-1): the run create + marker-ranking
          // request body limit — the app-owned `runs.max_body_bytes` config
          // surface (config.rs), the boot threading of the resolved value
          // (lib.rs / main.rs), the integration suite that proves the 413
          // over a real socket (tests/execution_engine/body_limit_test.rs)
          // and the promoted `http-body-util` edge (Cargo.toml): `BodyJson`
          // downcasts the wire-level length-limit failure to
          // `LengthLimitError`.
          p !== 'src-app/server/Cargo.toml' &&
          p !== 'src-app/server/src/config.rs' &&
          p !== 'src-app/server/src/lib.rs' &&
          p !== 'src-app/server/src/main.rs' &&
          p !== 'src-app/server/tests/execution_engine/body_limit_test.rs',
      ),
    ).toEqual([])
  })

  it('carries no status words and no literal design-example numbers in its own files (INV-4/5)', () => {
    // The status-word scan targets SHIPPED COPY that promises or announces
    // work not yet done. The kit `Input`/`MultiSelect` input-hint props
    // (spelled exactly like one of those status words) are INPUT AFFORDANCES,
    // not copy marks — their API occurrences (`placeholder="…"`,
    // `searchPlaceholder="…"`) are stripped before the word scan; any other
    // spelling in comments, copy or fixtures still fails. Same precision as
    // the txrintake scan (its ITEM-5); DRIFT-1 ITEM-6.
    const kitHintProp = new RegExp('place' + 'holder' + '\\s*=\\s*"[^"]*"', 'gi')
    const own = ownSourceFiles(MODULE_DIR)
      .map(p => readFileSync(p, 'utf8'))
      .join('\n')
      .replace(kitHintProp, '')
      .toLowerCase()
    const statusWords = ['to' + 'do', 't' + 'bd', 'place' + 'holder', 'coming so' + 'on', 'in pro' + 'gress']
    for (const word of statusWords) {
      expect(own).not.toContain(word)
    }
    // The boards' example facts (BusyResults/Results boards) — never code.
    const designExampleBareCounts = [
      'p04' + '12',
      'p03' + '88',
      '38 pa' + 'tients',
      '40 pa' + 'tients',
      '151 pa' + 'tients',
      '11 of ' + '12',
      '14 of ' + '38',
      'show all ' + '38',
    ]
    for (const phrase of designExampleBareCounts) {
      expect(own).not.toContain(phrase)
    }
  })

  it('spells no study literal in its own source files (INV-4)', () => {
    // The publish surface only — the test file itself may name the scanned
    // token (this build of the scan excludes `*.test.ts` files, which is
    // also how the module's copy stays scannable by the guard's own rules).
    const own = ownSourceFiles(MODULE_DIR)
      .filter(p => !/\.test\.(ts|tsx)$/.test(p))
      .map(p => readFileSync(p, 'utf8'))
      .join('\n')
      .toLowerCase()
    const studyRe = new RegExp('st' + 'ud(y|ies)', 'i')
    expect(studyRe.test(own)).toBe(false)
  })
})

describe('PROV-UR-1 — the path builders (reconcile-growth TEST-UR-11)', () => {
  it('builds the three documented paths', () => {
    expect(resultsPath('run-1')).toBe('/analysis/run-1/results')
    expect(compareResultsPath('run-1')).toBe('/analysis/run-1/results/compare')
    expect(methodResultsPath('run-1', 'landmark-cox-current')).toBe(
      '/analysis/run-1/results/methods/landmark-cox-current',
    )
  })

  it('keeps `compare` and `methods` reserved path words, never method ids', () => {
    // The route table has exactly the three routes: the segment after
    // /analysis/<runId>/results is either the literal `compare` or the
    // literal `methods`, and a method id is spliced only after `methods/`.
    const routes = routesOf(txrResultsModule).map(r => r.path)
    expect(routes).not.toContain(`${ROUTES}/:tab`)
    expect(methodResultsPath('run-1', 'compare')).toBe(
      '/analysis/run-1/results/methods/compare',
    )
    // The builders never interpolate the reserved words as id prefixes.
    const source = readFileSync(fileURLToPath(new URL('./routes.ts', import.meta.url)), 'utf8')
    expect(source).toContain('`/analysis/${runId}/results/compare`')
    expect(source).toContain('`/analysis/${runId}/results/methods/${methodId}`')
  })

  it('re-exports the three builders from the module barrel', () => {
    const barrel = readFileSync(fileURLToPath(new URL('./index.ts', import.meta.url)), 'utf8')
    expect(barrel).toContain("export * from './routes'")
  })

  it('README documents the routes, the events, the provider binding and the copy source', () => {
    const readme = readFileSync(fileURLToPath(new URL('./README.md', import.meta.url)), 'utf8')
    expect(readme).toContain('/analysis/:runId/results')
    expect(readme).toContain('txr:save-models-requested')
    expect(readme).toContain('txr:save-one-model-requested')
    expect(readme).toContain('ui-models')
    expect(readme).toContain('provider-owned')
    expect(readme).toContain('verbatim')
    expect(readme).toContain('design examples')
  })
})
