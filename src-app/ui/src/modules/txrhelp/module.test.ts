/**
 * TEST-HELP-4 — the txrhelp module shape + the `/help` route handoff
 * (ITEM-4, TEST-QA-4).
 *
 * The module is a framework module: auto-discovered by the loader glob in
 * `modules/loader.ts` (`import.meta.glob` over module.tsx files in the
 * modules tree), registering exactly the one `/help` route under the shell
 * layout, with NO store (the page is static content), NO slot, NO
 * component and NO permission predicate (all routes are `requiresAuth`
 * under the local single-user session).
 *
 * The no-edits assertions below run over the item's own delta (working tree
 * against HEAD while uncommitted; the tip commit's file set when committed
 * — the same dual-state convention the sibling module tests use). The
 * sanctioned exceptions of THIS item: `txrshell/module.tsx` (the `/help`
 * handoff) + `txrshell/pages/ShellPage.tsx` (the scaffold page the shell
 * no longer references — removed with the handoff) + the `txrintake` files
 * (the problem-list help links: module.tsx dependency line, the
 * TxrProblemList component, the TxrFileCard test's router wrapper and the
 * module test's stale pins) + the sibling module test files whose shell
 * pins the handoff invalidates (`txrhistory`, `txrmodels`, `txrrun`).
 *
 * The status-word / design-example-number / URL / study-token covers scan
 * the module's own publish surface (non-test source + comments).
 */
import { execFileSync } from 'node:child_process'
import { readdirSync, readFileSync, existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import path from 'node:path'
import { describe, expect, it } from 'vitest'
import type { AppModule } from '@txresbench/framework/module-system/types'
import txrHelpModule from './module'
import { TxrLayoutDef } from '../txrshell/module'
import txrShellModule from '../txrshell/module'
import { helpPath } from './index'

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
 * verified in (the sibling module tests' convention).
 */
function itemDelta(): string[] {
  // The tests run from `src-app/ui`, and git prints STATUS/LS-FILES paths
  // relative to the working directory while DIFF paths are repo-root
  // relative — so the three sources must be read from the ROOT with `-C`,
  // otherwise an untracked file (the new spec) would be dropped below.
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

/** Every `.ts`/`.tsx` file under the module dir (the publish surface). */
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
 * The shell file's change, as added/removed lines (the sibling tests'
 * convention; this item IS the newest shell-touching item, so while the
 * working tree is dirty the lookup takes the WORKING diff, and once
 * committed the nearest shell-touching commit is this item's).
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
  }
  const nearest = git(['log', '--format=%H', '-1', '--', SHELL])[0]
  if (nearest !== undefined) {
    const patch = parse(git(['diff', `${nearest}^`, nearest, '--', SHELL]))
    if (patch.added.length > 0 || patch.removed.length > 0) return patch
  }
  return { added: [], removed: [] }
}

describe('txrhelp module (TEST-HELP-4)', () => {
  it('registers as a framework module with the planned metadata', () => {
    expect(txrHelpModule.metadata).toEqual({
      name: 'txrhelp',
      version: '1.0.0',
      description: 'TxResBench help — what the app does and how to use it.',
    })
  })

  it('owns exactly the one help route, guarded under the shell layout', () => {
    const routes = routesOf(txrHelpModule)
    expect(routes.map(r => r.path)).toEqual(['/help'])
    for (const route of routes) {
      expect(route.requiresAuth).toBe(true)
      expect(route.layout).toBe(TxrLayoutDef)
      expect(route.permission).toBeUndefined()
    }
  })

  it('registers no store, no slot, no component and no predicate (the page is static content)', () => {
    expect(txrHelpModule.registerStores?.()).toEqual([])
    expect(
      (txrHelpModule as AppModule & { registerComponents?: unknown }).registerComponents,
    ).toBeUndefined()
    expect((txrHelpModule as AppModule & { registerSlots?: unknown }).registerSlots).toBeUndefined()
    expect(
      (txrHelpModule as unknown as Record<string, unknown>).shouldLoad,
    ).toBeUndefined()
    expect(txrHelpModule.initialize).toBeUndefined()
    expect(txrHelpModule.cleanup).toBeUndefined()
  })

  it('declares the router and the shell as framework dependencies', () => {
    expect(txrHelpModule.registerDependencies?.()).toEqual(['router', 'txrshell'])
  })

  it('is picked up by the loader auto-discovery glob', () => {
    const files = import.meta.glob('./**/module.tsx', { eager: true }) as Record<
      string,
      { default: unknown }
    >
    expect(Object.keys(files)).toContain('./module.tsx')
    expect(files['./module.tsx'].default).toBe(txrHelpModule)
  })

  it('routes the one lazy page the module declares', () => {
    const source = readFileSync(fileURLToPath(new URL('./module.tsx', import.meta.url)), 'utf8')
    expect(source).toContain('lazyWithPreload')
    expect(source).toContain("import('./pages/HelpPage')")
  })

  it('exposes the module façade through the barrel: the help path builder', () => {
    expect(helpPath()).toBe('/help')
    expect(helpPath('problem-r03')).toBe('/help#problem-r03')
    const barrel = readFileSync(fileURLToPath(new URL('./index.ts', import.meta.url)), 'utf8')
    expect(barrel).toContain("export * from './routes'")
    expect(barrel).toContain("export * from './types'")
    expect(barrel).toContain('problemAnchorOf')
  })

  it('does not change the generated client, the openapi, the guards, the loader or the server (DEC-15)', () => {
    const touched = itemDelta()
    // The qa-fixes ITEM-2 client surface (its DRIFT-1): the regenerated
    // `types.ts` (the new `ENV_IMAGE_MISSING` reason code + the
    // `total_no_env`/`cpus` eligibility+estimate fields) and the
    // regenerated `openapi.json` — the ONLY two generated files this item
    // moves; the pins stay strict for anything else under either prefix.
    // The qa-fixes3 ITEM-3 client surface (its own DRIFT-1): the
    // regenerated `apiEndpoints.ts` carries the new `Models.exampleSet`
    // route + `types.ts` the `ExampleSetState`/`ExampleSetResponse`
    // shapes.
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
          // generator's ITEM-3 rewrite (seeded family, the separate
          // predict table, the 10-column patients header), the regenerated
          // fixture expected bytes (including the new predict file) and
          // the network allowlist's doi.org entry (the ITEM-1 paper link
          // the guard flagged — the same user-opened-link class as
          // github.com).
          p !== 'scripts/file-validator/fixtures/expected/examples/predict-measurements.csv' &&
          p !== 'scripts/file-validator/fixtures/expected/templates/patients.csv' &&
          p !== 'scripts/network-allowlist.txt' &&
          // qa-fixes3 ITEM-5 (its own DRIFT-1): the real-data driver's
          // --example mode (the three use-example flows over the API) and
          // its unit test — scripts/dev-registry/e2e-real.py +
          // scripts/dev-registry/e2e_real.test.py.
          p !== 'scripts/dev-registry/e2e-real.py' &&
          p !== 'scripts/dev-registry/e2e_real.test.py',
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
          // crosschecked-chances (its own DRIFT-1): the estimate's cross-check
          // time factor — the calibration module carries the factor + the
          // sample tag (`calibration.rs`), the estimate/eligibility engines
          // thread the request's mode, the timing-sample store grows the
          // `crosschecked` column (the execution_engine migration + the
          // sqlite chain pin), the two eligibility mirrors (model_store /
          // pretrained_catalogue) take the mode field on the shared inventory
          // type, and the demo eligibility tests carry the new field.
          p !== 'src-app/server/src/modules/method_catalogue/calibration.rs' &&
          p !== 'src-app/server/src/modules/demo/eligibility.rs' &&
          p !== 'src-app/server/src/modules/model_store/eligibility.rs' &&
          p !== 'src-app/server/src/modules/pretrained_catalogue/eligibility.rs' &&
          p !== 'src-app/server/src/modules/execution_engine/migrations/202611260001_txr_timing_samples_crosschecked.sql' &&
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
    // The SANCTIONED exceptions (this item's own list, the txrhistory
    // precedent): the `/help` route handoff itself (`txrshell/module.tsx`
    // + the scaffold `ShellPage.tsx` it no longer references), the
    // `txrintake` files the problem-list help links touch (module.tsx
    // dependency line, `TxrProblemList.tsx`, the intake tests whose
    // problem-line pins the appended code link invalidates — TxrFileCard,
    // FilesPage, PredictFilesPage), the sibling module test files
    // whose shell/handoff pins this item maintains, and the qa-fixes
    // ITEM-1 cross-module fixes (its DRIFT-1): the `txrhistory` dir (the
    // RES-01 crash fix + its tests — sanctioned wholesale, the sibling
    // sweeps' convention), the null-vs-undefined
    // audit's finds in `txrintake/lib/flow.ts` + `txrrun/lib/format.ts` +
    // their tests, and the failed-run results state (RES-02) in the
    // `txrresults` pages/components/tests (the same file list the
    // `txrhistory` sweep sanctions, its own comment). The new `txrhelp` dir is an addition (a new
    // auto-discovered module), never an edit of an existing module.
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
          !p.startsWith('src-app/ui/src/modules/txrhelp/') &&
          !p.startsWith('src-app/ui/src/modules/txrlist/') &&
          !p.startsWith('src-app/ui/src/modules/txrhistory/') &&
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
          // (the runStatus precedent; the sibling log surfaces import it).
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
          p !== 'src-app/ui/src/modules/txrhistory/module.test.ts' &&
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
    // The specs under tests/ (ITEM-4's own light/dark + narrow render
    // check TEST-QA-4; the qa-fixes ITEM-3 pins in the two txr-run specs,
    // its own DRIFT-1) — nothing else under tests/ moves. The pin is
    // state-aware: `itemDelta` is the CURRENT item's delta, so in ITEM-4's
    // own uncommitted state the delta carries exactly the one spec, and
    // once ITEM-4 is committed a later item's delta carries NO tests/
    // change at all (the spec is part of HEAD, not of the later diff) —
    // the a-posteriori state was failing on the branch's own tip (the
    // qa-fixes plan commit), a stale-pin failure, recorded in qa-fixes
    // DRIFT-1 ITEM-1 #5. At most the sanctioned specs may ever move; a
    // later item adds its own to its own sweep.
    const testsTouched = touched.filter(p => p.startsWith('src-app/ui/tests/'))
    const sanctionedTests = new Set([
      'src-app/ui/tests/gallery-e2e/txr-help.spec.ts',
      'src-app/ui/tests/gallery-e2e/txr-run.spec.ts',
      // The qa-fixes3 ITEM-1 spec (its own DRIFT-1): the measured browser
      // tier of the redesign — the one-scroll-document, the under-1,500 px
      // page, the no-horizontal-overflow sweep and the resolved-colour
      // contrast floor in both themes (the E-story assertions ride the
      // sanctioned txr-run / txr-list specs).
      'src-app/ui/tests/gallery-e2e/txr-method-picker.spec.ts',
      'src-app/ui/tests/e2e/txrrun/run.spec.ts',
      'src-app/ui/tests/gallery-e2e/txr-results.spec.ts',
      'src-app/ui/tests/e2e/txr-results/results.spec.ts',
      // The qa-fixes ITEM-5 pins in the txr-models gallery spec: the
      // one-accounting totals line and the J subline/fixture growth + the
      // 390 px J story's no-overflow assertion (its own DRIFT-1).
      'src-app/ui/tests/gallery-e2e/txr-models.spec.ts',
      // The qa-fixes ITEM-6 pins in the two txr-intake specs (its own
      // DRIFT-1): the events-line + bounded draw-days + backtick-free
      // problem-line needles in the gallery story, and the same facts
      // through the real backend in the full e2e spec (the " of " fit
      // count, the 206-events/216-day patients line, "draws on 9 days").
      'src-app/ui/tests/gallery-e2e/txr-intake.spec.ts',
      'src-app/ui/tests/e2e/txrintake/txr-intake-full.spec.ts',
      // The qa-fixes ITEM-7 spec (its own DRIFT-1): the 390 px sweep over
      // every txr surface + the shell story + the dark no-light-only pass
      // (TEST-QF-7).
      'src-app/ui/tests/gallery-e2e/txr-theme-phone.spec.ts',
      // The qa-fixes ITEM-8 spec (its own DRIFT-1): the shell header +
      // design fonts under the REAL app at 390 px (TEST-QF-7's full-app
      // leg; the gallery frame cannot show the app router's layout) — the
      // item's one new spec under tests/.
      'src-app/ui/tests/e2e/txr-shell-phone.spec.ts',
      // The qa-fixes2 ITEM-1 spec (its own DRIFT-1): the theme switch under
      // the REAL app — click flips html.dark, the choice persists across a
      // reload and stays on every shell route, plus the 390 px label
      // collapse (TEST-QF2-1; the gallery arm rides the sanctioned
      // txr-theme-phone spec).
      'src-app/ui/tests/e2e/txr-theme-toggle.spec.ts',
      // The qa-fixes2 ITEM-4 spec (its own DRIFT-1): the global defects
      // under the REAL app — per-route document titles, the 404 screen for
      // unknown URLs, the one header focus ring, zero stream-reconnect
      // warnings across a full route walk (TEST-QF2-3).
      'src-app/ui/tests/e2e/txr-shell-global.spec.ts',
      // The qa-fixes ITEM-8 pin repair (its own DRIFT-1): the browser leg
      // of the file-validator decode pins the ITEM-6-regenerated example
      // bytes (the same stale-pin class as `src/lib/txr-files/parse.test.ts`,
      // which sits outside every sweep).
      'src-app/ui/tests/gallery-e2e/file-validator-parse.spec.ts',
      // The qa-fixes4 ITEM-7 re-verification spec (its own DRIFT-1): the
      // every-route leak walk + the session-guard browser leg (the ITEM-1
      // leak tier's own ROOT file — the ITEM-1 item's spec is swept here by
      // THIS item's edits, its own-sweep rule).
      'src-app/ui/tests/gallery-e2e/txr-internal-text.spec.ts',
      // The qa-fixes ITEM-8 re-verification repairs (its own DRIFT-1): the
      // stale pins + latent defects the full-backend run found and repaired
      // — the cannot-run time needle that predates ITEM-2's CM-4 (txr-list
      // gallery spec), the ENV_IMAGE_MISSING + D-CTA wording pins
      // (txr-models-full), and the copies-off flow's global-singleton
      // precondition (txr-history-full: the migration seeds `id = 1`, a
      // re-run of the flow against the same backend leaves it false).
      'src-app/ui/tests/gallery-e2e/txr-list.spec.ts',
      'src-app/ui/tests/e2e/txrmodels/txr-models-full.spec.ts',
      'src-app/ui/tests/e2e/txrhistory/txr-history-full.spec.ts',
      // The qa-fixes2 ITEM-7 pins in the txr-history gallery spec
      // (R2-09's Settings-line omission, the R2-10 dialog label/switch)
      // plus THIS item's re-verification pins (its own DRIFT-1 ITEM-8):
      // the narrow story's real-390 viewport (the pane measured the 1280
      // page — the media rules answer the window) and the R2-01 font pin
      // (the portalled confirm dialog carries the app face).
      'src-app/ui/tests/gallery-e2e/txr-history.spec.ts',
      // The qa-fixes3 ITEM-5 spec (its own DRIFT-1): the ONE-CLICK example
      // proof — per path, on a fresh start, click Use example → the landing
      // step (the file step) is filled + Continue enabled → Continue reaches
      // the next step (TEST-QF3-3's browser leg; the story answers the
      // example-family cassette + the ITEM-3 ready set).
      'src-app/ui/tests/gallery-e2e/txr-use-example.spec.ts',
      // The app-shell ITEM-1 spec (its own DRIFT-1): the primitives' browser
      // tier — the fixed document, the stationary header, the sticky table
      // header, the scroll restore, the breakpoint switch, the focus order
      // (TEST-AS-1's browser half).
      'src-app/ui/tests/gallery-e2e/txr-shell-primitives.spec.ts',
      // The app-shell ITEM-2 spec (its own DRIFT-1): the six part-1 pages'
      // measured routes — per route at 1440x900 / 1280x720 / 1024x768 the
      // routed area fits, ONE-TWO regions, the header never moves, the
      // sticky bytes (E section headers, F thead, the preview tables), the
      // pinned bars, PageDown scrolls, and the 390x844 flow leg
      // (TEST-AS-2's browser half).
      'src-app/ui/tests/gallery-e2e/txr-shell-routes.spec.ts',
      // results-table-height (its own DRIFT-1): the per-patient results
      // tables scroll inside their own bounded box, so the app-shell
      // ITEM-4 long-table legs (300-row heatmap, 95-row compare and
      // one-method views) scroll and pin against the table's box, not the
      // page region.
      'src-app/ui/tests/gallery-e2e/txr-shell.spec.ts',
      // demo-mode ITEM-6/7 (their own DRIFT-1 entries): the demo tier's
      // two specs — the three-paths browser proof (ITEM-6; this item only
      // touched the pretrained leg's comment) and the part-2 pages' tier
      // (ITEM-7: the recorded-results line, the shared-pool statements +
      // counters, the destructive controls' absence, the About-this-demo
      // section, the measured light/dark + 390 legs).
      'src-app/ui/tests/demo-e2e/txr-demo-pages.spec.ts',
      'src-app/ui/tests/demo-e2e/txr-demo-pages-7.spec.ts',
    ])
    expect(testsTouched.length).toBeLessThanOrEqual(sanctionedTests.size)
    for (const file of testsTouched) {
      expect(sanctionedTests, file).toContain(file)
    }
  })

  it('records the txrshell `/help` handoff: every scaffold route is gone, the comment names every takeover', () => {
    // The one route the shell keeps is the global catch-all (qa-fixes2
    // ITEM-4, R2-G2: an unknown URL renders the not-found screen instead of
    // the SDK router's silent redirect to `/`).
    expect(routesOf(txrShellModule).map(r => r.path)).toEqual(['*'])
    const shellSource = readFileSync(
      fileURLToPath(new URL('../txrshell/module.tsx', import.meta.url)),
      'utf8',
    )
    expect(shellSource).toContain('`txrintake` module')
    expect(shellSource).toContain('`txrmodels` module')
    expect(shellSource).toContain('`txrhistory` module')
    expect(shellSource).toContain('`txrhelp` module')
    expect(shellSource).not.toContain("path: '/'")
    expect(shellSource).not.toContain("path: '/models'")
    expect(shellSource).not.toContain("path: '/history'")
    expect(shellSource).not.toContain("path: '/help'")
    expect(fileURLToPath(new URL('../txrshell/pages/ShellPage.tsx', import.meta.url))).toBeTruthy()
    expect(existsSync(fileURLToPath(new URL('../txrshell/pages/ShellPage.tsx', import.meta.url)))).toBe(false)

    // The patch itself: with this item's working-tree diff the walk-back
    // takes THIS item's shell patch (qa-fixes2 ITEM-4 — the catch-all), so
    // the byte pin asserts THAT patch: removed lines are the old empty
    // `routes: []` only; added lines are the NotFoundPage import + the
    // catch-all comment block + the catch-all route block only. Byte-pins
    // "NO other change" (DEC-2). The earlier handoff patches (the `/help`
    // route removal, the ShellPage deletion) are inside HEAD now.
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
    const own = ownSourceFiles(MODULE_DIR)
      .filter(p => !/\.test\.(ts|tsx)$/.test(p))
      .map(p => readFileSync(p, 'utf8'))
      .join('\n')
      .toLowerCase()
      // The kit hint prop IS an API occurrence (the search field's
      // `placeholder="…"`) and is stripped before the word scan — the
      // txrhistory scan's convention (a "placeholder"-as-copy occurrence
      // still fails).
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
    // The other pages' board example facts — never help content constants.
    const designExampleBareCounts = [
      '151 pa' + 'tients',
      '38 pa' + 'tients',
      '40 pa' + 'tients',
      '231 da' + 'ys',
      '11 of ' + '12',
      '312 m' + 'b',
      '9 mo' + 'dels',
      '38 me' + 'thods',
      '26 of ' + '38',
      'p04' + '12',
      'p03' + '88',
    ]
    for (const phrase of designExampleBareCounts) {
      expect(own).not.toContain(phrase)
    }
    expect(own).not.toContain('http' + '://')
  })
  // (The study-literal scan the sibling modules carry is deliberately NOT
  // reproduced here: the Help page must name screen B "Your study" — the
  // product's own vocabulary, exactly the txrintake module's case. The
  // real rename guard excludes the txr module family by design (recorded
  // red + unwired on main, the txrintake README + OWNER-5), and THIS
  // module's copy inside the family is the guard's own exclusion — never a
  // baseline of a hit that should be fixed.)
})

