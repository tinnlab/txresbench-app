/**
 * TEST-HIST-1 — txrhistory module shape + the PROV-HIST-1/2 surface
 * (INV-5, INV-6, INV-7; ITEM-1).
 *
 * The module is a framework module: auto-discovered by the loader glob in
 * `modules/loader.ts` (`import.meta.glob` over module.tsx files in the
 * modules tree), registering exactly the one `/history` route under the
 * shell layout, with NO eager store (the history store registers
 * whole-store-lazy in its own file, the `datasets`/`txrresults` precedent
 * — `stores: []`), NO slot (K owns no dialog host: the log dialog is the
 * page's own component and K emits no event — PROV-HIST-8), NO component
 * and NO permission predicate (all routes are `requiresAuth` under the
 * local single-user session).
 *
 * The no-edits assertions below run over the item's own delta (working tree
 * against HEAD while uncommitted; the tip commit's file set when committed
 * — the same dual-state convention the sibling module tests use). The
 * plan's no-go list: no generated client, no OpenAPI, no guard/script, no
 * package.json line, no loader edit, no server path, and no edit inside an
 * existing module directory except the sanctioned pins:
 * `txrshell/module.tsx` (the `/history` route handoff, pinned separately
 * below) and the three sibling module-test files whose shell-route / sweep
 * pins the handoff invalidates and which this item maintains
 * (`txrintake`, `txrmodels`, `txrrun` module tests).
 *
 * The status-word / design-example-number / URL / study-token covers the
 * module's own publish surface (non-test source + comments — the same
 * scope the sibling scans use). Scanned tokens are built from split
 * literals so this test file itself stays clear of them.
 */
import { execFileSync } from 'node:child_process'
import { readdirSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import path from 'node:path'
import { describe, expect, it } from 'vitest'
import type { AppModule } from '@txresbench/framework/module-system/types'
import txrHistoryModule from './module'
import { TxrLayoutDef } from '../txrshell/module'
import txrShellModule from '../txrshell/module'
import { historyPath, FILTER_OPTIONS, PAGE_SIZE } from './index'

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
const SHELL = 'src-app/ui/src/modules/txrshell/module.tsx'

/**
 * The file set DELIVERED BY THIS ITEM, in either of the two states it is
 * verified in. Uncommitted (the item's own verification run): the working
 * tree against HEAD. Committed (the branch gate): the tip commit's diff.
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

/**
 * The shell file's change, as added/removed lines. The working tree first
 * (a LATER shell edit surfaces here and the pin sees it); when the working
 * tree has no shell change, the committed walk-back: the NEAREST commit
 * whose shell diff is non-empty — the item that last touched the shell.
 * The look-up is the full branch history, deliberately with NO window: the
 * shell handoff is ITEM-1's, and each later item's report-impl commit pair
 * pushes it one further back (the ITEM-3/7 walk-back-window fixes in the
 * `ui-models` ledger). The byte-shape assertions below are the pin; the
 * search breadth is a device detail, never a weakening.
 */
function shellPatch(): { added: string[]; removed: string[] } {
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
  const parse = (lines: string[]): { added: string[]; removed: string[] } => ({
    added: lines.filter(l => l.startsWith('+') && !l.startsWith('+++')).map(l => l.slice(1)),
    removed: lines.filter(l => l.startsWith('-') && !l.startsWith('---')).map(l => l.slice(1)),
  })
  if (git(['status', '--porcelain']).length > 0) {
    const working = parse(git(['diff', 'HEAD', '--', SHELL]))
    if (working.added.length > 0 || working.removed.length > 0) return working
    // The working tree is clean for the shell (a stale pin state): fall
    // through to the committed walk-back, like the clean-tree branch.
  }
  const nearest = git(['log', '--format=%H', '-1', '--', SHELL])[0]
  if (nearest !== undefined) {
    const patch = parse(git(['diff', `${nearest}^`, nearest, '--', SHELL]))
    if (patch.added.length > 0 || patch.removed.length > 0) return patch
  }
  return { added: [], removed: [] }
}

describe('txrhistory module (TEST-HIST-1)', () => {
  it('registers as a framework module with the planned metadata', () => {
    expect(txrHistoryModule.metadata).toEqual({
      name: 'txrhistory',
      version: '1.0.0',
      description: 'TxResBench history — everything you ran, newest first (screen K).',
    })
  })

  it('owns exactly the one history route, guarded under the shell layout', () => {
    const routes = routesOf(txrHistoryModule)
    expect(routes.map(r => r.path)).toEqual(['/history'])
    for (const route of routes) {
      expect(route.requiresAuth).toBe(true)
      expect(route.layout).toBe(TxrLayoutDef)
      expect(route.permission).toBeUndefined()
    }
  })

  it('registers an empty eager store list (the history store is whole-store-lazy) and no component, slot or predicate (PROV-HIST-8)', () => {
    // `stores: []` per PROV-HIST-3: the history store registers with
    // `registerLazyStore` in its own file (the `DatasetDetail` precedent),
    // so the module declares no eager store. K owns NO slot (no dialog
    // host — the log dialog is the page's own component) and emits no
    // event; PROV-HIST-8 pins no registration at all beyond the route.
    expect(txrHistoryModule.registerStores?.()).toEqual([])
    expect(
      (txrHistoryModule as AppModule & { registerComponents?: unknown }).registerComponents,
    ).toBeUndefined()
    expect((txrHistoryModule as AppModule & { registerSlots?: unknown }).registerSlots).toBeUndefined()
    expect(
      (txrHistoryModule as unknown as Record<string, unknown>).shouldLoad,
    ).toBeUndefined()
    expect(txrHistoryModule.initialize).toBeUndefined()
    expect(txrHistoryModule.cleanup).toBeUndefined()
    const source = readFileSync(fileURLToPath(new URL('./module.tsx', import.meta.url)), 'utf8')
    expect(source).not.toContain("import('./stores/")
    expect(source).not.toContain("from './stores/")
  })

  it('declares the router, the shell, the results, the run and the intake modules as framework dependencies', () => {
    expect(txrHistoryModule.registerDependencies?.()).toEqual([
      'router',
      'txrshell',
      'txrresults',
      'txrrun',
      'txrintake',
    ])
  })

  it('is picked up by the loader auto-discovery glob', () => {
    const files = import.meta.glob('./**/module.tsx', { eager: true }) as Record<
      string,
      { default: unknown }
    >
    expect(Object.keys(files)).toContain('./module.tsx')
    expect(files['./module.tsx'].default).toBe(txrHistoryModule)
  })

  it('routes the one lazy page the module declares', () => {
    const source = readFileSync(fileURLToPath(new URL('./module.tsx', import.meta.url)), 'utf8')
    expect(source).toContain('lazyWithPreload')
    expect(source).toContain("import('./pages/HistoryPage')")
  })

  it('exposes the module façade through the barrel: the history path builder and the host-state vocabulary (PROV-HIST-1/2)', () => {
    expect(historyPath()).toBe('/history')
    expect(PAGE_SIZE).toBe(20)
    expect(FILTER_OPTIONS.map(o => o.label)).toEqual([
      'All runs',
      'Learned and predicted',
      'Predicted with a saved model',
      'Stopped or failed',
    ])
    const barrel = readFileSync(fileURLToPath(new URL('./index.ts', import.meta.url)), 'utf8')
    expect(barrel).toContain("export * from './routes'")
    expect(barrel).toContain("export * from './types'")
    const types = readFileSync(fileURLToPath(new URL('./types.ts', import.meta.url)), 'utf8')
    expect(types).toContain("type TxrHistoryKindFilter")
    expect(types).toContain("type TxrHistoryStatusFilter")
    expect(types).toContain("type TxrHistoryFilter")
    expect(types).toContain("type TxrBucketLabel")
    expect(types).toContain("type TxrModeLabel")
    expect(types).toContain('interface TxrHistoryView')
    expect(types).toContain('interface TxrHistoryActions')
    expect(types).toContain('const PAGE_SIZE')
    expect(types).toContain('const FILTER_OPTIONS')
  })

  it('does not change the generated client, the openapi, the guards, the loader, the server or any other module (DEC-15)', () => {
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
          // qa-fixes2 ITEM-2 (location-neutral copy): the notice generator's
          // header reword — "the TxResBench application", not "desktop
          // application" (the generated THIRD-PARTY-NOTICES.md follows).
          p !== 'scripts/third-party.py' &&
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
          p !== 'scripts/network-allowlist.txt',
      ),
    ).toEqual([])
    // qa-fixes ITEM-7 (X1): the built-CSS url check — one script file
    // (`scripts/check-built-css-urls.mjs`, wired into the vite
    // closeBundle), sanctioned verbatim with the fonts fix.
    expect(touched.filter(p => p.startsWith('src-app/ui/scripts/') &&
          p !== 'src-app/ui/scripts/check-built-css-urls.mjs')).toEqual([])
    expect(touched.filter(p => p === 'src-app/ui/package.json')).toEqual([])
    expect(touched.filter(p => p === 'src-app/ui/package-lock.json')).toEqual([])
    expect(touched.filter(p => p === 'src-app/ui/scripts/domain-baseline.json')).toEqual([])
    expect(touched.filter(p => p === 'src-app/ui/src/modules/loader.ts')).toEqual([])
    // The whole server half of the qa-fixes ITEM-2 delta (its DRIFT-1):
    // the method_catalogue eligibility/estimate/routes/types rework
    // (CM-1/CM-6/CM-7), the execution_engine environment-classify detail,
    // the model_store + pretrained reason-code vocabulary growth and the
    // method_catalogue API test, plus the execution_engine types/README + the
    // integration tests whose ENV_UNKNOWN pins the one-vocabulary change
    // reclassifies (DRIFT-1 ITEM-2 #2) — pinned verbatim; anything else under
    // `src-app/server/` still fails.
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
    expect(
      touched.filter(
        p =>
          p.startsWith('src-app/server/') &&
          // predict-card-merge (its DRIFT-1): the merged model list's two
          // action pins — `frontend_catalog.rs` (the committed-context pin,
          // its own test) + the regenerated `frontend-actions.json`.
          p !== 'src-app/server/src/modules/mcp/frontend_catalog.rs' &&
          p !== 'src-app/server/src/modules/mcp/frontend-actions.json' &&
          p !== 'src-app/server/src/modules/method_catalogue/types.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/eligibility.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/estimate.rs' &&
          p !== 'src-app/server/src/modules/method_catalogue/routes.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/orchestrator.rs' &&
          // marker-choice-leave-out (its DRIFT-1): the leave-out question
          // scope — `marker_rank::in_marker_question` + the bundle/orchestrator
          // sites that apply it, so step 3, step 4 and the run agree.
          p !== 'src-app/server/src/modules/execution_engine/marker_rank.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/bundle.rs' &&
          // bug-download-messages (its DRIFT-1): the env-download message
          // fixes — the plain reason details + base-progress poll + the app
          // log lines + percent clamp (orchestrator.rs above, envimage.rs,
          // method_env.rs) and the reason sanitiser's plain-at-source test
          // (err_sanitiser.rs).
          p !== 'src-app/server/src/modules/execution_engine/envimage.rs' &&
          p !== 'src-app/server/src/modules/sandbox/method_env.rs' &&
          p !== 'src-app/server/src/modules/err_sanitiser.rs' &&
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
          p !== 'src-app/server/src/modules/method_catalogue/catalogue.rs' &&
          p !== 'src-app/server/tests/method_catalogue/catalogue_hygiene_test.rs' &&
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
          p !== 'src-app/server/src/modules/history_store/repository.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/repository.rs' &&
          // crosschecked-chances: the timing-sample `crosschecked` column (migration + sqlite chain pins) and the calibration sample tag.
          p !== 'src-app/server/src/modules/execution_engine/migrations/202611260001_txr_timing_samples_crosschecked.sql' &&
          p !== 'src-app/server/src/modules/method_catalogue/calibration.rs' &&
          p !== 'src-app/server/tests/sqlite/apply_chain.rs' &&
          p !== 'src-app/server/tests/sqlite/final_layout.rs' &&
          // session-token-renewal: the local session's access token is NOT
          // permanent — the OpenAPI description (localsession/mod.rs) and the
          // renewal integration test (tests/auth/mod.rs) move with the item.
          p !== 'src-app/server/src/modules/localsession/mod.rs' &&
          p !== 'src-app/server/tests/auth/mod.rs' &&
          // bug-run-request-size (its DRIFT-1): the run create + marker-ranking
          // request body limit — the app-owned `runs.max_body_bytes` config
          // surface (config.rs), the boot threading of the resolved value
          // (lib.rs / main.rs), the integration suite that proves the 413
          // over a real socket (tests/execution_engine/body_limit_test.rs),
          // the execution_engine test-node pin (tests/execution_engine/mod.rs)
          // and the promoted `http-body-util` edge (Cargo.toml): `BodyJson`
          // downcasts the wire-level length-limit failure to
          // `LengthLimitError`.
          p !== 'src-app/server/Cargo.toml' &&
          p !== 'src-app/server/src/config.rs' &&
          p !== 'src-app/server/src/lib.rs' &&
          p !== 'src-app/server/src/main.rs' &&
          p !== 'src-app/server/tests/execution_engine/body_limit_test.rs' &&
          p !== 'src-app/server/tests/execution_engine/mod.rs',
      ),
    ).toEqual([])
    // app-shell ITEM-1 (its DRIFT-1): the desktop window's minimum size — the one
    // desktop file the item touches (the window config lives in the crate, not
    // the Tauri conf JSON).
    expect(
      touched.filter(
        p =>
          p.startsWith('src-app/desktop/') &&
          p !== 'src-app/desktop/tauri/src/lib.rs',
      ),
    ).toEqual([])
    // The sanctioned exceptions: the `/history` route handoff itself
    // (`txrshell/module.tsx`, pinned separately below), the scaffold
    // `ShellPage.tsx` the `/help` handoff removes, the sibling module
    // test files whose pins this item maintains, the `txrintake` files the
    // validation problems' help links touch (module.tsx dependency line,
    // `TxrProblemList.tsx`, the TxrFileCard test's router wrapper) + the
    // new `txrhelp` module dir (a new auto-discovered module is an
    // addition, not a global edit), and the qa-fixes ITEM-1's own
    // cross-module fixes: the failed-run results state (RES-02 —
    // `txrresults` pages/components/tests), the null-vs-undefined audit
    // across the txr family (`txrrun/lib/format.ts`, `txrintake/lib/flow.ts`
    // + their tests — RES-01's audit half).
    // Nothing else outside this module moves.
    // The qa-fixes ITEM-2 cross-module surface (its DRIFT-1): the
    // `txrlist` module dir — the item's list/estimate/format rework
    // (CM-1's no-env count, CM-4's rounded durations, CM-5's dark-mode
    // checkboxes), sanctioned wholesale per the sibling-dir convention —
    // the whole `txrrun` module dir — the run screens' qa-fixes ITEM-2
    // settings rework + ITEM-3's running-page rework (header/strip/tabs/
    // table/log-panel/at-a-time, its DRIFT-1), sanctioned wholesale per
    // the sibling-dir convention — and the `txrintake` preview
    // fixtures/pins the estimate/eligibility field additions require.
    // The qa-fixes ITEM-4 shell touch (its DRIFT-1, RES-09): the
    // `txrshell/TxrLayout.tsx` nested-landmark fix — the layout's
    // `<main>` becomes a `<div>` (each route already renders its own
    // `<main>`; the four `txrintake` pages take the `role="main"`).
    expect(
      touched.filter(
        p =>
          p.startsWith('src-app/ui/src/modules/') &&
          !p.startsWith('src-app/ui/src/modules/txrhistory/') &&
          !p.startsWith('src-app/ui/src/modules/txrhelp/') &&
          !p.startsWith('src-app/ui/src/modules/txrlist/') &&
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
          // shell's catch-all route itself (module.tsx is sanctioned above;
          // the module test pins the routes array).
          p !== 'src-app/ui/src/modules/txrshell/lib/document-title.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/document-title.test.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/pages/NotFoundPage.tsx' &&
          p !== 'src-app/ui/src/modules/txrshell/pages/NotFoundPage.test.tsx' &&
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
          // (the log dialog and the running panel hide the same setlocale
          // lines; this module's K dialog imports it — the runStatus
          // precedent).
          p !== 'src-app/ui/src/modules/txrshell/lib/logNoise.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/logNoise.test.ts' &&

    // qa-fixes ITEM-7 (X3): the session guard's loading/failure
    // surface is tokenized with the pages (its own ink was a
    // hard-coded light hex — a light flash before the app loads).
          p !== 'src-app/ui/src/modules/session/SessionGuard.tsx' &&
          // qa-fixes4 ITEM-4 (its DRIFT-1): the session bootstrap's retry/
          // error state (R3-intake-8) — the store's retry ladder + the
          // store/guard tests; the guard file itself is the ITEM-7-sanctioned
          // tokenization file above.
          p !== 'src-app/ui/src/modules/session/Session.store.ts' &&
          p !== 'src-app/ui/src/modules/session/Session.test.tsx' &&
          // qa-fixes4 ITEM-7 (its DRIFT-1): the session bootstrap's gallery story + special route
          // (the failing-mint browser leg, R3-intake-8) — the ITEM-4-sanctioned files' sibling.
          p !== 'src-app/ui/src/modules/session/gallery.tsx' &&
          !p.startsWith('src-app/ui/src/modules/txrrun/') &&
          !p.startsWith('src-app/ui/src/modules/txrresults/') &&
          !p.startsWith('src-app/ui/src/modules/txrmodels/') &&
          !p.startsWith('src-app/ui/src/modules/txrintake/') &&
          // demo-mode ITEM-5 (its DRIFT-1): the new `demo` module dir —
          // additions, not global edits (the sibling-dir convention).
          !p.startsWith('src-app/ui/src/modules/demo/') &&
          // predict-card-merge (its DRIFT-1): the predict path's ONE shared
          // step vocabulary — `txrshell/lib/flowSteps.ts` (+ its test) gains
          // the `choose-models` step of the merged model list.
          p !== 'src-app/ui/src/modules/txrshell/lib/flowSteps.ts' &&
          p !== 'src-app/ui/src/modules/txrshell/lib/flowSteps.test.ts',
      ),
    ).toEqual([])
  })

  it('records the txrshell `/history` handoff: the route is gone, the handoff comment is there, nothing else in the shell moves', () => {
    // The current shell state (all four handoffs' result): no screen route
    // — `/help` left the shell with the ITEM-4 handoff (`txrhelp` owns it);
    // the ONE route the shell keeps is the global catch-all (qa-fixes2
    // ITEM-4, R2-G2: an unknown URL renders the not-found screen instead of
    // the SDK router's silent redirect to `/`).
    expect(routesOf(txrShellModule).map(r => r.path)).toEqual(['*'])
    const shellSource = readFileSync(
      fileURLToPath(new URL('../txrshell/module.tsx', import.meta.url)),
      'utf8',
    )
    expect(shellSource).toContain('`txrhistory` module')
    expect(shellSource).not.toContain('ShellPage') // the scaffold component left with the `/help` route
    expect(shellSource).not.toContain("path: '/history'")

    // The patch itself: with this item's working-tree diff the walk-back
    // takes THIS item's shell patch (qa-fixes2 ITEM-4 — the catch-all), so
    // the byte pin asserts THAT patch: removed lines are the old empty
    // `routes: []` only; added lines are the NotFoundPage import + the
    // catch-all comment block + the catch-all route block only. Byte-pins
    // "NO other change" (DEC-2). The earlier handoff patches `/help`
    // removal, `ShellPage` deletion etc.) are inside HEAD now.
    const { added, removed } = shellPatch()
    const commentLine = (l: string) => /^(\s*\/\*\*|\s*\*(?:\s.*)?|\s*\*\/)$/.test(l)
    const routeBlockLine = (l: string) =>
      [
        "import { NotFoundPage } from './pages/NotFoundPage'",
        '  routes: [',
        '    {',
        "      path: '*',",
        '      element: <NotFoundPage />,',
        '      requiresAuth: true,',
        '      layout: TxrLayoutDef,',
        '    },',
        '  ],',
      ].includes(l)
    expect(removed.length).toBeGreaterThan(0)
    expect(removed).toEqual(['  routes: [],'])
    for (const line of added) {
      // The new comment block words the catch-all (asserted on the source
      // above); every added line is comment text or the catch-all route
      // block.
      expect(commentLine(line) || routeBlockLine(line)).toBe(true)
    }
    expect(added).toContain("      path: '*',")
  })

  it('carries no status words, no literal design-example numbers and no URL literal in its own copy (INV-5/6)', () => {
    // The scan's target is SHIPPED COPY — the module's own source and
    // comments; any spelling there fails. Test files are excluded, the
    // same scope the sibling token scans use: they PIN the boards' bytes
    // as EXPECTED values, which is precisely what an INV-5/6 scan must
    // allow outside shipped copy. The kit hint prop IS an API occurrence
    // (the search field's `placeholder="…"` / kit `searchPlaceholder`)
    // and is stripped before the word scan — the txrresults scan's
    // convention (a "placeholder"-as-copy occurrence still fails).
    const own = ownSourceFiles(MODULE_DIR)
      .filter(p => !/\.test\.(ts|tsx)$/.test(p))
      .map(p => readFileSync(p, 'utf8'))
      .join('\n')
      .toLowerCase()
      .replace(new RegExp('search' + 'place' + 'holder' + '\\s*=\\s*"[^"]*"', 'gi'), '')
      .replace(new RegExp('place' + 'holder' + '\\s*=\\s*"[^"]*"', 'gi'), '')
    const statusWords = [
      'to' + 'do',
      't' + 'bd',
      'place' + 'holder',
      'coming so' + 'on',
      'in pro' + 'gress',
    ]
    for (const word of statusWords) {
      expect(own).not.toContain(word)
    }
    // The K board's example facts — never code or fixture constants
    // (INV-6): the four-run footer, the usage figure, the row counts and
    // the spelled-out durations are design examples.
    const designExampleBareCounts = [
      '4 ru' + 'ns',
      '312 m' + 'b',
      '38 pa' + 'tients',
      '151 pa' + 'tients',
      '22 pa' + 'tients',
      '64 pa' + 'tients',
      '2 me' + 'thods',
      '3 minutes 10 se' + 'conds',
    ]
    for (const phrase of designExampleBareCounts) {
      expect(own).not.toContain(phrase)
    }
    expect(own).not.toContain('http' + '://')
  })

  it('spells no forbidden literal in its own source files (INV-5)', () => {
    const own = ownSourceFiles(MODULE_DIR)
      .filter(p => !/\.test\.(ts|tsx)$/.test(p))
      .map(p => readFileSync(p, 'utf8'))
      .join('\n')
      .toLowerCase()
    const tokenRe = new RegExp('st' + 'ud(y|ies)', 'i')
    expect(tokenRe.test(own)).toBe(false)
  })
})
