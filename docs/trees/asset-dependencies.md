# Decision tree: asset dependencies

Design doc: [docs/designs/asset-dependencies.md](../designs/asset-dependencies.md)
(rewritten 2026-12-18 as a milestone work plan; reasoning stays here)

## Goal

Bring the asset dependency design to a state where it can be implemented
without further design discussion: every question it raises is answered,
deferred with a stated reason, or ruled out of scope, and the design doc
reflects those answers.

## Status summary

| ID | Question | Status |
| --- | --- | --- |
| D | Decisions agreed before this tree | resolved |
| Q1 | Priority semantics | resolved |
| Q2 | Consistent views across cascades | resolved |
| Q3 | Staleness details | resolved |
| Q4 | Frame budget | resolved |
| Q5 | Retrying stale assets | resolved |
| Q6 | Deduplication identity | resolved |
| Q7 | Freeing assets that are in the graph | resolved |
| Q8 | Cycle failure behavior | resolved |
| Q9 | Build panics | resolved |
| Q10 | Error payloads | resolved |
| Q11 | Testing strategy | resolved |
| Q12 | Implementation order | resolved |

---

## D. Decisions agreed before this tree

Status: resolved

Recorded so that a walk knows they are settled. Any of them can be reopened by
adding a child question here. Details are in the design doc section named.

- D.1 Required deps must be `Ready` before build; a failed required dep fails
  the dependent with `DependencyFailed`. (Dependency semantics)
- D.2 Optional deps are never waited on, including in-flight ones; `Pending`
  and `Failed` both appear as `None`; `Pending → Failed` triggers no rebuild.
  (Dependency semantics)
- D.3 All deps are declared in `Loader::parse`; `Descriptor::deps` is removed.
  (Declaring dependencies)
- D.4 `Deps` holds strong guards until the dependent seals; duplicate
  declarations are idempotent, required wins. (Declaring dependencies)
  Amended by Q7.3.6: the dependent's `Guard` (via its `DepHolder`) owns the
  dependency guards until seal; `Deps` keeps only keys and kinds.
- D.5 `parse` must be deterministic for the same input bytes. (Declaring
  dependencies)
- D.6 Typed `Required<A>` / `Optional<A>` tokens; `Fetch::get` is infallible.
  (Fetching dependencies)
- D.7 Dedup map `(TypeId, AssetPath) -> weak guard`, behind a `Mutex`;
  path-less descriptors are never deduplicated. (Asset identity)
  Amended by Q6.1: key is `(TypeId A, TypeId D, AssetPath, u128 identity)`.
- D.8 Main-thread-only dependency graph with retained `BuildFn`, `Deps` and
  dependent keys per unsealed node. (Dependency graph)
- D.9 Cycle detection on parse-result arrival, over required and optional
  edges; the arriving asset fails with `Cycle`. (Cycle detection)
- D.10 Topological builds, persistent dirty set, dirtying keyed off value
  replacement; optional dependents dirtied only on loader-visible change.
  (Scheduling)
- D.11 `BuildFn: Fn`, `build` takes `&Parsed`; retain until seal; seal when all
  deps are final; re-parse only for hot reload. (Rebuild and retention)
- D.12 `Store::set` swaps in place, drops old value immediately, bumps a
  per-slot version exposed via `Registry::version`. (Swapping values)
- D.13 First-build failure → `Failed`; rebuild failure → keep value, stale, no
  version bump, no dirtying. (Failed rebuilds) Amended by Q9.2: a
  panicking build also drops its retained inputs and seals.
- D.14 No new state enum; public `AssetState`/`AssetStatus` unchanged; phases
  derived from store state plus graph membership through one helper;
  `Registry::is_final`. (State model)
- D.15 All main-thread asset work is budgeted; forward progress is a hard
  constraint. (Frame budget)
- D.16 Simulation logic must not branch on asset readiness, staleness or
  version. (Determinism)

---

## Q1. Priority semantics

Status: resolved
Source: design doc open question 1

`Priority` currently only orders worker queues, and its declaration order
differs from its service order.

- **Q1.1** What does each level (`Critical`, `Streaming`, `Idle`) promise?
  Does `Critical` bypass the frame budget (e.g. during loading screens)?
  Status: resolved
  - Decided (Q4.6): budget size comes from the asset mode, not priority;
    priority only orders which assets go first.
  - Fact (`pool.rs:204`): `Priority { Critical, Idle, Streaming }`, serviced
    Critical > Streaming > Idle on parse queues only (`select_biased!`,
    strict); I/O queue is FIFO across priorities; main-thread phases ignore
    priority.
  - Answer: `Priority { High, Normal, Low }`, default `Normal`. Promise is
    relative order only, strict, at every queued stage: `High` is served
    before waiting `Normal`/`Low` work, `Normal` before `Low`; `Low` runs only
    when nothing higher waits. No latency promise. Never bypasses the budget.
  - Reasoning: latency cannot be promised (disk, mode, budget); order is what
    the system controls; strict order is simplest to reason about ("`High`
    never waits behind `Low`") and matches `select_biased!`.
  - Consequence: every queued stage must honor priority (Q1.7), and
    dependencies/dedup must not let a `High` asset wait on a starved `Low`
    load (Q1.2, Q1.3).
- **Q1.2** Does a dependency inherit its dependent's priority (priority
  inversion)? Status: resolved (children resolved)
  - Fact: loaders choose dep priority in `Requester::load(desc, priority)`;
    `parse` is not told its own asset's priority.
  - Answer: a required dependency's effective priority is the highest among
    its direct requesters and its waiting required dependents. Raise only,
    never lower; once raised it stays raised even if the raiser goes away.
    Optional dependencies are not raised.
  - Reasoning: keeps `High` from waiting behind `Low` (Q1.1). Optional deps
    are never waited on. A literal override could lower a dep another
    requester needs high. Sticky raise only matters for shared deps (an
    unshared dep dies with its dependent) and avoids per-asset tracking of
    requesting priorities.
  - Rejected: fall back to the highest remaining requester when the raiser
    dies (needs per-asset priority tracking for little gain).
  - **Q1.2.1** How does a raise reach required deps transitively, including
    deps declared later while a parse is still running? Status: resolved
    - Answer: each asset's `Guard` owns a metadata block holding `priority:
      AtomicU8` and its `DepHolder`; holder entries are `(DepKind,
      Arc<dyn ErasedGuard>)` so a holder reaches each child's metadata
      untyped (replaces `Arc<dyn Any>` from Q7.3.6). `raise(root, p)` is an
      iterative worklist: pop asset; `fetch_max(p)`; if old ≥ p skip; else
      copy its required children out of the holder (lock released) and push
      them. The system applies the rule: `Deps::require` (1) locks the
      dependent's holder and pushes `(Required, guard)`, then (2) reads the
      dependent's current priority and raises the child. `optional` pushes
      without raising. The loader's `Requester::load` priority is only the
      dep's initial (direct-request) priority.
    - Reasoning: lock-free, raise-only, idempotent; stops at assets already
      ≥ p, so shared subgraphs and undetected cycles terminate; one lock
      held at a time (no deadlock between opposite-direction raises); no
      stack growth on deep chains. Push-then-read in `require` closes the
      race with a concurrent raise of the dependent (either `require` reads
      the new value or the raiser finds the pushed child).
    - Rejected: passing priority into `parse` (snapshot only; relies on
      every loader; no path for later raises); mutex per priority (needless
      serialization); channel/notify for raises (latency where immediacy is
      needed); recursive walk (stack depth).
    - Consequence: workers and main-thread phases read the atomic when
      choosing work (feeds Q1.2.2, Q1.7).
  - **Q1.2.2** How is work already queued at a lower priority (I/O or parse
    queue) moved up when raised? Status: resolved
    - Fact: `Pool::submit` sends each job once to a fixed crossbeam channel
      (three parse channels, one FIFO I/O channel); entries cannot be
      reordered or removed.
    - Answer: claimable job slots. Queues carry `Arc<JobSlot { stage,
      job: Mutex<Option<StageJob>> }>`; a popper `take()`s the job and skips
      on `None`. The asset's metadata holds `queued: Mutex<Weak<JobSlot>>`
      for the currently queued stage. On a successful `fetch_max`, the raise
      walk upgrades it and enqueues a duplicate entry at the new priority.
      On read completion the I/O worker stores the parse slot in `queued`,
      then reads the current priority and enqueues at that level.
    - Reasoning: duplicate-and-skip works with non-reorderable channels
      (user's idea); the mutex `take` makes the claim exactly-once; `Weak`
      keeps finished jobs from being held; store-then-read (worker) vs
      raise-then-read (raiser) guarantees one sees the other (worst case a
      harmless duplicate).
    - Consequence: every queue, I/O included, is one channel per priority,
      served in strict order (answers the I/O half of Q1.7.2). At most two
      stale entries per stage per job. The raise walk needs the pool
      senders (reachable via `Shared` from `Deps` and dedup).
- **Q1.3** When a deduplicated load is requested at a different priority, does
  the second request change the first's priority? Status: resolved
  - Answer: covered by Q1.2: a higher request raises it (sticky); a lower
    one changes nothing.
- **Q1.4** Do rebuilds run at the asset's own priority or the cascade root's?
  Status: resolved
  - Answer: each asset's own current priority (its metadata atomic).
  - Reasoning: matches build selection (Q1.7.1); a root's priority would
    starve `High` dependents of a `Low` change, or lift `Low` dependents of
    a `High` change above other `High` work. Priority only spreads along
    required-edge raises (Q1.2).
- **Q1.5** Can priority change after a load is requested (streaming by
  distance)? Status: deferred
  - Answer so far: raises only (second request via dedup, required-edge
    propagation), sticky. No lowering.
  - Reason: no concrete use case yet. Dropping handles cancels; non-urgent
    loads can be requested at `Normal`/`Low` up front. Lowering only adds
    "keep loading, but behind other work" for assets requested high.
  - Sketch (for when reopened): per-level claim counters per asset (one
    claim per handle and per required holder entry; effective = highest
    nonzero level), not a requester list. Cost: lowering must propagate
    down required edges and race with raises; reverses sticky raise
    (Q1.2).
  - Reopen if: a concrete use case for lowering appears.
- **Q1.6** Is `Idle` starvation under sustained `Streaming` load acceptable?
  Status: resolved
  - Answer: yes (Q1.1). `Low` is speculative; never running under sustained
    load is correct. Anything that must load should be `Normal`.
  - Rejected: aging or weighted service (unneeded given `Low`'s meaning).
- **Q1.7** Should main-thread ingestion and builds respect priority at all, or
  only worker queues? Status: resolved
  - Decided (Q1.1): every queued stage honors priority, including I/O
    (FIFO today) and main-thread ingestion and builds. Open: how.
  - **Q1.7.1** How do builds combine priority with topological order (a
    `High` node may depend on a `Normal` node that must build first)?
    Status: resolved
    - Fact: along required edges there is no conflict: sticky raises keep a
      required dep ≥ its waiting dependents, so the highest-priority node
      with all required deps `Ready` is always valid.
    - Answer: pick the highest-priority buildable/dirty node; topological
      order applies within a priority level. Across levels on an optional
      edge, priority wins: a dirty `High` C builds before its dirty `Low`
      optional dep B, and rebuilds again when B's rebuild dirties it.
    - Reasoning: keeps Q1.1 ("`High` never waits behind `Low`") and D.2
      (optional deps never waited on) without exceptions. The double build
      is rare (rebuild cascade + optional edge + differing priorities) and
      bounded (one extra per change of B); C always has a usable value;
      transient inconsistency is the Q2 case.
    - Rejected: topological order wins (C could wait forever behind a
      starved `Low` B, contradicting Q1.1 and D.2); raising B along the
      optional edge while C waits (contradicts Q1.2, optional deps are not
      raised).
  - **Q1.7.2** How do ingestion and the I/O queue order by priority (one
    queue per priority, or other)? Status: resolved
    - Fact: results go through one FIFO channel (`qtx`) drained with
      `try_recv`.
    - Answer: I/O as Q1.2.2. Ingestion is a third slot stage (`Ingest`):
      results are sent as `Arc<JobSlot>` on one channel per priority; the
      parse worker stores the slot in `queued`, then reads the current
      priority and sends at that level. The main thread takes its next
      ingestion item in strict priority order; raises after send duplicate
      the entry as in Q1.2.2.
    - Reasoning: one mechanism for every queued stage (read, parse,
      ingest); a `High` result no longer waits behind a backlog of `Low`
      results.
- **Q1.8** Should the declaration order of `Priority` match its service order?
  Status: resolved
  - Answer: yes: declared `High, Normal, Low`, matching service order
    (Q1.1).
- **Q1.9** What should the priority levels be named (current names
  `Critical`/`Streaming`/`Idle` likely need reworking, and `Streaming`
  could clash with mode names)? Status: resolved
  - Raised in: Q4.6
  - Answer: `High`, `Normal`, `Low` (Q1.1); urgency names, no clash with
    `AssetMode`.

## Q2. Consistent views across cascades

Status: resolved
Source: design doc open question 2

While a cascade spans frames, game code can see a new B alongside a C built
from the old B.

- **Q2.1** Is inconsistency during rebuild cascades acceptable for now, given
  it only arises on rebuilds and not initial loads? Status: resolved
  - Answer: yes. Game code may see mixed old/new values while a cascade is
    in flight.
  - Reasoning: without hot reload the only rebuild triggers are optional
    deps settling and app retry of stale/failed assets: rare, shallow,
    short windows. Staging would reverse D.12's immediate drop and add two
    read APIs and cascade groups. D.16 confines the effect to presentation.
  - Consequence: tolerance rule: code reading one asset's data through
    another (e.g. sprite indices into an atlas) must tolerate mismatches
    between them during a cascade (bounds-check, clamp or skip; never
    panic).
  - Doc: updated (work plan rewrite).
- **Q2.2** If consistency is needed, is opt-in (hybrid) the model? Status:
  deferred
  - Reason: not needed until rebuilds are frequent and deep.
  - Reopen: the hot-reload design, or a concrete mixed-view case the
    tolerance rule cannot contain.
  - Sub-questions kept for that design:
  - **Q2.2.1** How are new values staged until the cascade completes?
  - **Q2.2.2** What are the two read APIs (latest vs. last consistent)?
  - **Q2.2.3** What defines a cascade group, and how do overlapping groups
    merge?
  - **Q2.2.4** What bounds how long publication can be held back?
  - **Q2.2.5** What granularity: global, per asset type, per read?

## Q3. Staleness details

Status: resolved
Source: design doc open question 3

- **Q3.1** How is staleness exposed to apps: a registry query, a field
  alongside the state, an event only? Status: resolved
  - Answer: `Registry::stale(handle) -> Option<Arc<AssetError>>` (through
    the phase helper), plus events later (`RebuildFailed { key, error }` on
    becoming stale, a refresh event on clearing). Not in `AssetState` /
    `AssetStatus` (D.14); a stale asset is `Ready`. Sim code must not call
    it (D.16).
  - Reasoning: audiences are tooling/debug overlays, tests and retry logic,
    all served by a query with the cause. Render/audio fallbacks do not
    need it: a stale value is a valid earlier build; fallbacks belong in
    the build.
  - Doc: updated (work plan rewrite).
- **Q3.2** What does the slot store: a flag, the `Arc<AssetError>` of the
  failed rebuild, or the version it fell behind at? Status: resolved
  - Answer: `Option<Arc<AssetError>>` of the failed rebuild.
  - Reasoning: the error is the useful part and is already created for
    logging/events; the version is redundant since a failed rebuild does
    not bump it (D.13).
- **Q3.3** Is staleness transitive (C built from a stale B)? Status:
  resolved
  - Answer: no. Only an asset whose own rebuild failed is stale. Explaining
    an older C via stale deps is a diagnostic walk, not state.
  - Reasoning: C's value is consistent with B's visible value (stale B
    does not dirty dependents); only fixing B helps C, so retrying C is the
    wrong action; one error slot cannot distinguish C's own failure from an
    upstream one.
  - Rejected: transitive staleness (user's first answer; computable, since
    C cannot seal before B, and self-clearing via dirtying, but conflates
    causes).
- **Q3.4** Can an app request a rebuild of a stale asset before it seals, from
  retained `Parsed`? Status: resolved
  - Answer: yes, via `retry(desc, priority)` (Q6.2) extended to stale
    assets. Unsealed: rebuild from retained `BuildFn`/`Parsed`, no
    re-parse. Sealed: re-parse in place with the supplied descriptor; on
    success swap value, bump version, clear staleness; on failure keep the
    value, stay stale with the new error (D.13). Fresh/`Pending`: no-op.
  - Reasoning: one entry point for "make this healthy"; only the system
    knows whether inputs are retained. Re-parsing an unsealed asset is the
    deferred two-dep-set problem (Q7.3.6.1), so unsealed must rebuild from
    inputs; a sealed holder is empty, so re-parse is safe. Helps transient
    failures (device loss, OOM, limits, timing panics); deterministic ones
    re-fail, acceptable since deliberate. Source fixes before seal are hot
    reload's job.
  - Consequence: metadata `status` also tracks stale/retrying-stale so
    concurrent `retry` calls on a stale asset CAS once; a stale asset
    being retried still reads as `Ready` (it has a value).
  - Doc: updated (work plan rewrite).
  - **Q3.4.1** How does a `retry` of a stale, unsealed asset reach the
    main-thread graph, given `retry` may run on a worker? Status:
    resolved
    - Raised in: design doc rewrite
    - Answer: after winning `Stale → RetryingStale`, `retry` prepares the
      full `LoadJob` (descriptor included) and sends `RetryRequest { key,
      job }` on a retry channel, drained by the main thread as its own
      budgeted phase. Unsealed: mark dirty, drop the job (rebuild from
      retained inputs). Sealed: submit the job (re-parse in place). Dead or
      no longer stale: drop, restore `status`. `Failed` retries unchanged
      (worker resubmits directly, Q6.4).
    - Reasoning: only the main thread knows sealing, and sealing can happen
      at any time; the sealed path needs the descriptor, which only the
      caller has, so the request must carry it.
    - Rejected: a `sealed` flag read by the worker (races with sealing;
      main thread would still need the descriptor).
    - Doc: updated (M4.5, M5.5).

## Q4. Frame budget

Status: resolved
Source: design doc "Frame budget" (proposed, not decided) and open question 4

- **Q4.1** Time-based budget checked between items, or adaptive count budget?
  Status: resolved
  - Fact: `process_queued_assets` (`registry.rs:127`) has no budget today;
    drains all frees then all results.
  - Answer: time-based, checked between items, with an injectable clock.
  - Reasoning: clock reads are negligible next to any item; worst overrun is
    one item (consistent with Q7.5.3); injectable clock makes budget
    behavior deterministic in tests.
  - Consequence: answers the budget half of Q11.1; worker determinism still
    open there.
  - Doc: updated (work plan rewrite).
- **Q4.2** Is per-loader cost estimation (skip items whose estimate exceeds
  the remaining budget) in scope now? Status: deferred
  - Reason: overrun is bounded by one item (Q4.1); no evidence yet that it
    matters. Skipping also raises what runs instead and topo-order effects.
  - Reopen if: profiling shows frame overruns from items started late in
    the budget.
  - Sketch (for when reopened): time each item (clock already read between
    items), EMA per phase for frees/ingestion and per loader type for
    builds. Pitfalls: cold start needs a seed; outliers within a type;
    skipping large items risks starvation, so forward progress must still
    guarantee them.
  - Alternative to revisit with it (raised in Q4.8.1): floor measured in
    items rather than time, either counted (forward progress = N items, no
    estimator) or N × per-type estimate. Helps only when single items exceed
    the time floor; worst overrun grows to N items; an estimate-based floor
    would move estimates across the registry/platform boundary (Q4.6).
- **Q4.3** Does forward progress mean one item per frame overall or per phase?
  Status: resolved
  - Answer: phases interleave round-robin, one item at a time, under the
    single time budget checked between items; empty phases are skipped. The
    first item of each frame always runs (forward progress), and the phase
    that goes first rotates each frame.
  - Reasoning: no phase is starved by another's backlog; backlogged phases
    drain at equal item rates, so frees keep pace with builds during a level
    swap (bounding the two-levels peak); worst overrun stays one item.
  - Rejected: one forced item per phase (user's first answer). A floor, not
    a share: a later phase crawls at one item per frame behind a backlog,
    and worst overrun triples.
  - Rejected: fixed time shares per phase (more complex, no clear gain);
    weighted round-robin (premature without profiling).
  - Consequence: a build pass must tolerate ingestion and frees between its
    items, including nodes added mid-pass (extends Q7.6.3's removal
    tolerance). Topological order holds among currently buildable nodes.
  - Doc: updated (work plan rewrite).
- **Q4.4** In what order do phases (frees, ingestion, builds) run? Status:
  resolved
  - Answer: covered by Q4.3: cyclic order frees → ingestion → builds, with
    the starting phase rotating each frame. Order only sets ties within a
    round.
- **Q4.5** Should parse-result ingestion be exempt from the budget to keep the
  graph current? Status: resolved
  - Answer: no; budgeted like the other phases.
  - Reasoning: an un-ingested result leaves its asset `Pending`, which only
    delays dependents (required wait, optional see `None`, nothing seals);
    it never causes a wrong build. It holds no guards (they live in the
    dependent's `DepHolder`). Round-robin already gives ingestion a fair
    share; an exemption would leave mass arrivals unbounded.
- **Q4.6** Where does the budget value come from (config, per-frame argument to
  `process_queued_assets`, fixed)? Status: resolved
  - Fact: `process_queued_assets()` takes no args; winit calls it once per
    frame after sim ticks, before render (`platform/winit.rs:175`). Only the
    platform knows frame timing; only the game knows if it is loading.
  - Answer: the game selects an asset mode; each mode defines a `(share,
    floor)` in `AssetConfig`. Each frame the platform computes
    `budget = max(floor, min(share × T, R))` (floor relative to T, Q4.8.1)
    and passes it as a `Duration`
    to `process_queued_assets`. T = target frame time (from the platform's
    target rate; `AssetConfig` fallback when uncapped). R = T − measured sim
    time − render estimate (moving average of recent frames).
  - Reasoning: share × T expresses intent and is predictable in normal
    frames; R backs off when the game is heavy, keeping loading screens at
    target rate; floor keeps real progress on overloaded frames (accepting
    small overrun there). Registry stays timing-agnostic; the platform side
    is a pure, testable function.
  - Rejected: per-frame value with a single config default (no way for the
    game to signal loading vs gameplay); share of target only (overruns
    when sim/render are heavy); share of remaining only (collapses to the
    forced item under load, lags spikes).
  - Consequence: mode = how much time assets get; priority = which assets
    go first. Feeds Q1.1.
  - Doc: updated (work plan rewrite).
- **Q4.7** Cycle search can be expensive in large graphs. Is that cost
  acceptable inside one ingestion item, or does the search itself need to be
  bounded or incremental? Status: deferred
  - Fact: only unsealed nodes can form a cycle (a sealed node's deps were
    final before it sealed), so the search walks the in-flight graph only,
    from the arriving node through its deps; un-ingested deps have no node
    and end the search. Worst case: roughly quadratic over a large level
    load with shared deps; one ingestion item can exceed the budget.
  - Reason: acceptable for now; bounded to in-flight loads, and items per
    frame are budgeted.
  - Reopen if: profiling shows ingestion spikes during large loads.
- **Q4.8** What asset modes exist, what are their default `(share, floor)`,
  and how does the game set the current mode (registry setter, context)?
  Status: resolved (Q4.8.4 deferred)
  - Raised in: Q4.6
  - Constraint: workers must see the mode if it limits them (Q4.9), so the
    registry likely holds it; the platform reads it to compute the budget.
  - Decided: two enums. Asset system: `AssetMode { Throttled, Balanced,
    Eager }`, named by how hard asset work pushes; `AssetConfig` maps each to
    `(share, floor)` and worker limits. Engine: `GameMode { Waiting, Quiet,
    Playing }`, named by what the game is doing; the engine translates it to
    an `AssetMode`. Default mapping: `Waiting → Eager`, `Quiet → Balanced`,
    `Playing → Throttled`.
  - Reasoning: the asset crate stays free of game-state concepts and is
    testable against `AssetMode` directly; `GameMode` gives game authors
    intent-level names and can drive other subsystems later.
  - Rejected: `GameMode` only, with no `AssetMode` (asset crate would know
    game state; tests go through the engine mapping).
  - **Q4.8.1** Default `(share, floor)` per `AssetMode`? Status: resolved
    - Answer: floors are relative, `floor = floor_share × T`. Defaults
      (share / floor share): `Throttled` 10% / 3%, `Balanced` 35% / 6%,
      `Eager` 85% / 25%. Uncapped fallback T = 1/60 s. All overridable in
      `AssetConfig`; tune by profiling.
    - Reasoning: a relative floor gives assets the same fraction of wall time
      on overloaded frames at any frame rate; an absolute floor grows that
      fraction with fps (0.5 ms is 3% at 60 fps, 12% at 240 fps).
    - Rejected: absolute floors (above).
  - **Q4.8.2** How is the current mode set (registry setter for
    `AssetMode`; where `GameMode` lives and how the engine applies it)?
    Status: resolved
    - Fact: `update` gets `&ApplicationContext` (shared; no `&mut Registry`
      calls). `EngineCommand`s (`commands.rs:7`) are drained in
      `about_to_wait` (`platform/winit.rs:228`), after `redraw`.
    - Answer: starting `GameMode` in `EngineConfig` (default `Quiet`, i.e.
      `Balanced`). The game changes it with `EngineCommand::SetGameMode`; the
      platform stores the `GameMode`, maps it, and calls a registry setter
      for `AssetMode`. The registry holds the current `AssetMode`; the
      platform reads it for the budget (and workers for Q4.9). Asset tests
      call the setter directly. `AssetConfig` holds per-`AssetMode` params.
    - Reasoning: one source of truth (`GameMode`) on the game side; follows
      the existing `SetPresentMode`/`SetTickFreq` pattern.
    - Rejected: default `AssetMode` in `AssetConfig` alongside a `GameMode`
      command (two sources of truth; startup `GameMode` undefined).
    - Consequence: a mode change takes effect on the next frame's budget.
  - **Q4.8.3** Can the game override the `GameMode → AssetMode` mapping?
    Status: resolved
    - Answer: no. The mapping is fixed; games tune each `AssetMode`'s
      parameters (and later worker limits) in `AssetConfig`.
    - Reasoning: the mapping is one-to-one, so tuning parameters can express
      any remapping (two `GameMode`s alike = equal parameters); an override
      adds surface with no expressiveness.
    - Consequence: heavy tuning can make `AssetMode` names misleading;
      accepted.
  - **Q4.8.4** `GameMode`'s wider engine design (other subsystems reacting,
    transitions, ownership)? Status: deferred
    - Reason: engine scope; only assets are being implemented now. Implement
      just enough of `GameMode` to exist and map to `AssetMode`.
    - Reopen when: another subsystem needs to react to game mode, or an
      engine-level design is started.
- **Q4.9** How does a mode limit worker threads (fewer active parse/I/O
  threads during gameplay), given the pool spawns a fixed set at startup?
  Status: resolved
  - Raised in: Q4.6 (user: modes should extend to worker limits)
  - Answer: a per-`AssetMode` cap on concurrently running parse jobs, as a
    share of `parse_threads` (min 1), in `AssetConfig`. Defaults:
    `Throttled` 50%, `Balanced` 75%, `Eager` 100%. Threads stay spawned;
    workers take a permit before pulling a job and return it after.
    Lowering the cap never preempts running parses (takes effect as jobs
    finish); raising it wakes waiting workers.
  - Reasoning: protects cores for sim/render during gameplay, which the
    main-thread budget cannot; a cap changes atomically where respawning
    threads is slow.
  - Rejected: changing thread count (slow, fiddly); limiting I/O threads
    (mostly blocked, little CPU; revisit if decompressing readers appear);
    mode deciding which priorities run (priority = what first, mode = how
    much); OS thread priority (platform-dependent; possible later add-on).
  - Consequence: the registry holds the cap (atomic) and permit state,
    updated on `AssetMode` change.
  - Doc: updated (work plan rewrite).

## Q5. Retrying stale assets

Status: resolved
Source: design doc open question 5

- **Q5.1** Is a sealed, stale asset acceptable indefinitely? Status:
  resolved
  - Answer: yes; stale until the app calls `retry`. No automatic retry.
  - Reasoning: the value is a valid earlier build; staleness is visible
    (`stale`, events later) and fixable (`retry`); without hot reload only
    transient failures could recover, and an automatic policy (when, how
    often, which errors) is not worth it now.
- **Q5.2** If not, what triggers a retry, and does retrying re-parse (since
  sealed nodes have dropped `Parsed`)? Status: resolved
  - Answer: covered by Q3.4: explicit `retry`; rebuild from inputs before
    seal, re-parse in place after.
  - Raised in: Q6.2 (explicit in-place `retry(desc, priority)` exists for
    `Failed` assets; may extend to stale ones)

## Q6. Deduplication identity

Status: resolved
Source: raised by Claude while building the tree

- **Q6.1** The dedup key is `(TypeId, AssetPath)`. If two descriptors share a
  path but differ in other settings (loader options, import parameters), are
  they the same asset? If not, what goes into the key? Status: resolved
  - Fact: descriptors carry settings beside the path (`TextureDefinition {
    depth, dimension, source }`, `ShaderDefinition { layout, source }`);
    loaders are registered per `(asset type, descriptor type)`;
    `Descriptor` requires no `Hash`/`Eq`.
  - Answer: different settings or descriptor type = different asset. Key is
    `(TypeId of A, TypeId of D, AssetPath, u128)`. The u128 comes from a
    required `Descriptor::identity(&self, &mut IdentityHasher)` (no default)
    in which each descriptor writes the settings that change the built
    asset; the system adds A, D and path; `source` is never included.
    `IdentityHasher` is 128-bit (e.g. xxh3-128) with `write_f32`/`write_f64`
    hashing normalized bits (`-0.0` → `0.0`, one NaN).
  - Reasoning: descriptor chooses its identity (labels excluded, layout
    refactors don't change identity); floats work without `Hash`/`Eq`;
    128-bit collisions negligible, so the map stores no descriptors; a
    required method prevents silently deduplicating on path alone.
  - Rejected: path-only key (the 2D-vs-array texture bug); hashing the whole
    descriptor (accidental identity, floats); associated `type Identity:
    Hash + Eq` compared exactly (per-descriptor structs, float wrappers,
    erased storage in the map).
  - Consequence: amends D.7's key. Identity must be deterministic (D.5).
  - Doc: updated (work plan rewrite).
- **Q6.2** If an asset at a path has `Failed` but is still alive, does a new
  load of that path return the failed asset, or start a fresh load? Status:
  resolved
  - Answer: an ordinary `load` returns the failed asset. Retrying is
    explicit: `Requester::retry::<A, D>(desc, priority)` resolves identity;
    if the existing asset is `Failed` it is retried in place (same key,
    back to `Pending`, all holders see it); if `Pending`/`Ready` it is
    returned as-is; if absent it loads normally. A retried load runs a
    retry parse, in which the parse's own `Requester::load` calls behave as
    `retry`, so failed deps are retried in place with the descriptors the
    parse supplies; the marker carries into their parses. Propagation is
    downward only.
  - Reasoning: implicit retry on every request causes retry storms for
    deterministic failures (many requests, every frame), splits identity
    (old holders stuck on `Failed`, two assets per key), and re-fails
    cycles; with final-state events the app learns of failure and decides.
    Re-supplying the descriptor avoids retaining one per failed asset;
    identity matching needs no handle. Downward propagation finds failed
    deps through ordinary requests with no stored descriptors or edges.
  - Rejected: fresh load on any request for a failed asset (above);
    retry as a new asset (identity split).
  - Consequence: `Failed` is not permanent (`retry` can return it to
    `Pending`); natural event point later. Retrying a dep does not retry
    dependents that failed on it; the app retries those. Stale assets may
    reuse the entry point (Q5.2).
  - Doc: updated (work plan rewrite).
- **Q6.3** When are dead weak entries removed from the dedup map? Status:
  resolved
  - Answer: while processing each free (same budgeted item). The guard
    carries its dedup key (`None` for path-less descriptors) and the free
    removes that entry only if it still points to the freed asset (by
    `ErasedKey` or `Weak::ptr_eq`); a replacement by a newer load of the
    same identity is left alone.
  - Reasoning: the free names exactly what died, so removal is one map
    operation per death with no scan; a separate stage would scan the
    whole map and need its own budget slot.
  - Rejected: separate sweep stage in `process_queued_assets` (above);
    leaving dead entries until re-requested (unbounded growth with unique
    paths).
- **Q6.4** Can two requests for the same path race on workers such that both
  miss the map and start separate loads? Status: resolved
  - Answer: one critical section per request under the map lock: lookup;
    on hit, upgrade, raise priority, return; on miss, allocate key, create
    guard and metadata, insert `Weak`. Loader/identity/route resolution
    happens before the lock (errors insert nothing); building and
    submitting the job after it. For `retry`, the metadata gains an atomic
    `status` the main thread sets to `Failed` when storing a failure;
    under the map lock `retry` CASes `Failed → Retrying`, and only the
    winner resubmits.
  - Reasoning: at most one live asset per identity; exactly one submitter;
    keeps cycle detection's one-key-per-identity assumption. Lock holds
    only a lookup, an alloc and an `Arc` creation. CAS settles concurrent
    `retry`/`load` races off the main thread.
  - Consequence: sharded map is the escape hatch if profiling shows
    contention.
- **Q6.5** Between a worker's `Failed → Retrying` CAS and the main thread
  noticing, the store still says `Failed`. How does the store slot move
  back to `Pending` for a retry? Status: resolved
  - Raised in: Q6.4
  - Answer: no message. The single phase helper (D.14) also reads the
    metadata `status`; store `Failed` + status `Retrying` reads as
    `Pending`. All public reads (`get_built`, status lookups) and
    required-dep checks go through it. On ingesting the retried result the
    main thread writes the store, then sets `status` to match.
  - Reasoning: visible on every thread the moment the CAS wins; no reset
    message to order against results; dependents ingested during a retry
    wait (same path as deps with no node yet) instead of failing.
  - Rejected: reset message on its own channel (could be processed after a
    fast retry's result and overwrite it); main-thread-only `retry` (retry
    parses call it from workers).
  - Consequence: the stale `Failed(err)` stays in the slot, hidden by the
    helper; nothing may read store state bypassing the helper.

## Q7. Freeing assets that are in the graph

Status: resolved
Source: raised by Claude while building the tree

Dependents are stored as plain keys, not guards, so an unsealed node's own
asset can be freed while it is still in the graph.

Facts from the current code (2026-12-15), for framing:

- The only signal that an asset died is the `ErasedKey` its `Guard` sends on
  drop. The registry learns of it when it drains the free channel, which
  happens before queued results each frame (and will be budgeted, D.15).
- `Store::free` bumps the slot generation and releases the id; the allocator
  hands the id out again at `generation + 1`. `ErasedKey` equality includes
  type, id and generation.
- `Store::set` silently ignores a key whose generation is older than the
  slot's, so a late result for a freed asset is already discarded.
- A `LoadJob` holds only the key (inside its `SubmitFn`), not the asset's
  guard. A worker parsing a dead asset doesn't know it is dead.
- Between a guard dropping and its free being drained, the asset is dead but
  the registry still treats it as live.

Questions:

- **Q7.1** What happens to a node whose asset is freed while it is waiting or
  built-but-unsealed? Is it removed immediately, or left to seal naturally?
  Status: resolved
  - Answer: removed immediately when the free is processed, or earlier when a
    liveness check finds it dead (Q7.6.3), whichever comes first. Removal drops its
    `BuildFn` (and `Parsed`) and its `Deps` (and guards), and takes it out of
    the dirty and buildable sets.
  - Reasoning: a freed asset can never be read, so keeping retained inputs and
    guards, or rebuilding it, is pure waste.
  - Consequence: a node being freed never has live dependents, because each
    dependent holds its guard. With Q7.2's eager cleanup, its dependents list
    is empty at free time. This is a debug-assertable invariant (feeds Q11.2).
  - Doc: updated (work plan rewrite).
- **Q7.2** How are stale dependent keys in other nodes cleaned up, and how is a
  reused key (new generation) kept from being mistaken for the old dependent?
  Status: resolved
  - Answer: when a dependent's node is removed, its key is removed from the
    dependents list of each of its dependencies (found via its `Deps`). Graph
    keys are full `ErasedKey`s (type, id, generation), so a reused id never
    matches an old dependent.
  - Reasoning: the dependent's own `Deps` already lists every node that holds
    its key, so cleanup costs O(its deps) and nothing has to be skipped later.
  - Doc: updated (work plan rewrite).
- **Q7.3** When a dependent is freed, are loads it started for its
  dependencies (and nobody else holds) cancelled, or left to finish and then
  free? Status: resolved
  - Decided: yes, add a cancellation path, driven by liveness only; shape
    settled in Q7.3.1–Q7.3.7.
  - Fact: if liveness drives cancellation (Q7.6.1), it propagates without an
    explicit signal: dropping a dependent's `Deps` drops the guards that keep
    its dependencies' loads alive. Cancellation is cooperative: running work
    only stops where it checks.
  - **Q7.3.1** Where do workers check for cancellation (before read, before
    parse, before submit)? Status: resolved
    - Answer: covered by Q7.6.5: before read and before parse; not between
      parse and submit.
  - **Q7.3.2** Do loaders get a cancellation check to poll during long
    parses, or is cancellation invisible to loaders? Status: resolved
    - Answer: invisible to loaders for now. Fan-out is stopped without loader
      cooperation (Q7.3.6); polling for long parses is deferred (Q7.3.7).
    - Fact: today a running parse of a dead asset finishes, submits, and is
      discarded at ingestion. Its `Deps` guards keep the loads it declared
      alive until then, so those pass their own checks and can declare more;
      each level of depth adds a parse duration plus a frame of ingestion
      latency before the subtree dies. Bounded but compounding.
    - Decided: the cost splits into fan-out (dead parse keeps starting and
      holding dependency loads) and worker time (one long dep-free parse runs
      to completion). Fan-out must be addressed now (Q7.3.6); worker time is
      deferred (Q7.3.7) unless the same fix covers it.
    - **Q7.3.6** How is fan-out from a dead parse stopped? Status: resolved
      - Answer: the dependent's guard owns its dependency guards. Each
        `Guard<A>` owns an `Arc<DepHolder>` (`Mutex<Vec<Arc<dyn Any + Send +
        Sync>>>`, allocated lazily or only for assets with deps). `Deps` holds
        a `Weak<DepHolder>` plus keys and kinds only. `require`/`optional`
        upgrade the holder briefly and push the dep guard; if the upgrade
        fails the parent is dead and the guard is dropped. `require(h:
        Handle<A>) -> WeakHandle<A>` takes the handle by value; `Parsed`
        stores `WeakHandle`s. At seal, the guards are taken out of the holder
        and dropped.
      - Reasoning: ties child lifetime to parent liveness, not parse
        duration; the last parent handle dropping releases all dep guards
        immediately, mid-parse, with no worker cooperation. Taking handles
        by value makes the holder the sole strong owner, so loads started by
        a dead parse die at their first check.
      - Rejected: liveness check inside `require` only. Deps declared before
        death (typical: declare from header, then heavy parse) stay alive
        for the whole parse.
      - Rejected: Go-context-style tree cancellation. Deps form a DAG
        (dedup); cancelling a dead parent's children would kill loads a live
        parent shares. Refcounting already computes "all parents dead".
      - Consequence: amends D.4 (guards owned by the dependent's guard;
        `Deps` keeps keys and kinds).
      - Consequence: exception to Q7.6.1's no-upgrade rule, for the
        `DepHolder` only, never an asset guard. A worker can thus drop dep
        guards and send their frees; the parsed asset itself never.
      - Consequence: a loader cloning a handle into `Parsed` or elsewhere
        keeps the dep alive; documented misuse.
      - Doc: updated (work plan rewrite).
      - **Q7.3.6.2** What do `require`/`optional` return (Q7.3.6 says
        `WeakHandle<A>`, D.6 says typed tokens), and how does a built value
        keep a dep alive after seal? Status: resolved
        - Raised in: design doc rewrite
        - Answer: typed `Required<A>`/`Optional<A>` tokens, handle taken by
          value. Add `Fetch::handle(Required<A>) -> Handle<A>` and
          `Fetch::handle_optional(Optional<A>) -> Option<Handle<A>>`
          (clone the guard from the dependent's holder; non-empty during
          builds), and `weak()` on tokens for plain lookups.
        - Reasoning: `WeakHandle` carries no kind, losing the compile-time
          required/optional split and infallible `get` (D.6); by-value
          was Q7.3.6's point. After seal the holder is empty and the
          loader gave its handle away, so a built value needing its dep
          (material → texture) must take a strong handle deliberately at
          build time; `Parsed` still holds none.
        - Consequence: amends Q7.3.6's return type.
        - Doc: updated (M2.3).
      - **Q7.3.6.1** On hot-reload re-parse, the new parse declares a new dep
        set while the old set must stay alive until the new build succeeds.
        How does the holder hold both and switch between them? Status:
        deferred
        - Raised in: Q7.3.6
        - Reason: only arises when re-parsing an unsealed asset (sealed
          holders are already empty); nothing in scope does that. Hot reload
          stays a non-goal of this design and gets a follow-up design.
        - Rejected: making hot reload a goal here. It reopens D.4, D.8, D.11,
          D.14 and Q2.1's rationale and roughly doubles the tree.
        - Reopen when: the hot-reload follow-up design starts.
    - **Q7.3.7** Should a long parse of a dead asset stop early to free its
      worker? Status: deferred
      - Reason: waste does not multiply; one worker for one parse.
      - Reopen if: the Q7.3.6 fix also covers it, or profiling shows dead
        parses starving a priority queue.
  - **Q7.3.3** Can an in-flight read be cancelled, and does that need
    `AssetReader` support? Status: resolved
    - Fact: `AssetReader::read(&self, path) -> io::Result<Bytes>` is one
      blocking call; one impl (`FileReader`); reads run on a shared I/O pool
      (`cfg.io_threads`) serving all priorities, so a dead read blocks every
      queued read behind it.
    - Answer: yes, now. `AssetReader` becomes `open(&self, path) ->
      io::Result<Box<dyn Read + Send>>`. The I/O worker reads in fixed chunks
      (preallocating from size when known), checks liveness between chunks,
      and stops if dead; drop closes the source.
    - Reasoning: small (one impl, ~20–30 lines of loop, plus a chunked test
      reader Q11 needs anyway); same model as Go `io.Reader`; enables
      streaming/progress later.
    - Consequence: cancellation is per chunk; a stalled single `read` call
      still blocks. Non-streamable readers (mmap, whole-entry decompression)
      return one chunk and are effectively uncancellable mid-read.
    - Consequence: adds a check point between read chunks (extends Q7.6.5).
    - Doc: updated (work plan rewrite).
  - **Q7.3.4** Is liveness the only cancellation trigger, or can an app cancel
    a load explicitly while still holding its handle? Status: resolved
    - Answer: liveness is the only trigger; cancelling means dropping your
      handles. No explicit cancel API.
    - Reasoning: a handle means "I want this asset"; with shared assets
      (dedup, dependents) an explicit cancel either overrides other holders
      or only withdraws the caller's claim, which dropping already does.
      Ref-counted engines treat cancel as releasing your claim. Keeping a
      load "for later" means keeping the descriptor and calling `load` again
      (dedup returns it if still alive).
    - Rejected: explicit cancel while holding a handle (decided, then
      reversed the same day). Its semantics questions (shared holders,
      resulting state, effect on required dependents, reloading through the
      same handle) were dropped with it.
  - **Q7.3.5** When a load is cancelled before its parse result is submitted,
    what does the main thread see: no result at all, or a result it discards
    (Q7.4)? Status: resolved
    - Answer: nothing. A job that skips read or parse as dead never calls
      `SubmitFn`; the asset disappears when its free is processed.
    - Reasoning: nothing waits on a dead asset's result (no live dependents,
      Q7.1), the free releases the slot, and a pre-parse job holds no `Deps`.
    - Consequence: a future `Cancelled` event (event bus integration) can be
      derived at free processing (slot freed while still `Loading`), needing
      no worker signal.
- **Q7.4** What happens when a parse result arrives for an asset already
  freed? (Confirm existing behavior still holds with the graph.) Status:
  resolved
  - Answer: the graph discards it: no node is created, and its `Deps` (and
    guards) are dropped, which can cancel or free its dependencies.
  - Reasoning: no reason it can't. The store already discards such results;
    the graph must too, or the node would leak (see Q7.7). The check
    mechanism depends on Q7.6.1.
  - Doc: updated (work plan rewrite).
- **Q7.5** Removing a freed node drops its `Deps` guards, which can free its
  dependencies, which can free their dependencies. Are these chained frees
  processed in the same frame, and how do they count against the budget?
  Status: resolved
  - Proposed by user: run the entire chain in the same frame (rejected,
    Q7.5.1).
  - Conflict: D.15 budgets frees. Unloading a level can free thousands of
    assets, each dropping a built value (possibly GPU resources). If Q7.6.1 is
    adopted, deferred frees cause no correctness problems.
  - **Q7.5.1** Why must the chain finish in the same frame: correctness,
    memory pressure, or predictability? Status: resolved
    - Answer: it need not. Chains may span frames.
    - Reasoning: with liveness checks, an undrained free causes no
      correctness problem, only delayed slot reuse and memory release. The
      free channel persists across frames, so spanning needs no machinery.
    - Fact: chains through `DepHolder`s are instant (guard drop is
      synchronous, on the dropping thread); chains through handles held in
      built values advance one level per drained free.
    - Rejected: run the whole chain in the same frame (user's earlier
      proposal); it was not based on a requirement.
  - **Q7.5.2** Are frees exempt from the budget (amending D.15), or budgeted
    like everything else? Status: resolved
    - Answer: budgeted like everything else; D.15 unchanged.
    - Consequence: unloading a level while loading the next, frees compete
      with ingestion/builds, so peak memory can briefly cover both. Feeds
      Q4.4 (phase order).
  - Fact (Q7.6.3): frees now originate in two places: the free channel and
    liveness checks during ingestion/build, which remove the node inline and
    drop its `Parsed`, `BuildFn` and `Deps` (possibly large, possibly chaining).
  - **Q7.5.3** Should graph cleanup (cheap: remove node, edges) and value drop
    (possibly expensive: drop the built value) be split, so one is immediate
    and the other budgeted? Status: resolved
    - Answer: no split. Each free (graph cleanup plus store free) is one
      budgeted item.
    - Reasoning: liveness removal already does graph cleanup early for nodes
      a pass touches; dead nodes left in the graph do no work. wgpu defers
      resource destruction internally, so GPU drops are usually cheap.
    - Consequence: assumes a budget checked between items, where an
      expensive item overruns by at most itself. Feeds Q4.1.
- **Q7.6** While a free sits undrained (deferred by the budget, or sent
  mid-frame), the dead asset may still be rebuilt or ingested. Is that wasted
  work acceptable, or does liveness need to be checked some other way?
  Status: resolved
  - Fact: a `Weak<Guard<A>>` fails to upgrade exactly when the last handle
    drops, with no queue latency. The dedup map (D.7) is designed to hold
    these.
  - Fact (code, 2026-12-15): `Handle<A>` is `Arc<Guard<A>>`, but the public
    `WeakHandle<A>` is only a `Key<A>`, not a `std::sync::Weak`; it cannot
    tell whether the asset is alive. No `Weak<Guard>` exists in the code yet.
  - **Q7.6.4** Does the wasted work matter enough to address now, or is it
    acceptable until the free is drained? Status: resolved
    - Answer: address it now.
    - Reasoning: the waste peaks during mass drops (level unload mid-load),
      exactly when the free backlog is longest; and cancellation (Q7.3) needs
      a death signal anyway.
  - **Q7.6.5** Which work must be skipped for a dead asset: worker read, worker
    parse, ingestion, first build, rebuild? Status: resolved
    - Answer: check at the start of all four stages (read, parse, ingestion,
      build/rebuild) and skip if dead. No check between parse and submit.
    - Reasoning: check cost is negligible next to any stage; parse starts
      dependency loads and ingestion holds dependency guards, so both spread
      waste. Ingestion check catches the parse-to-submit gap a frame later.
    - Raised: read and parse run on workers without store access; the check
      mechanism must not need the store (see Q7.6.1, Q7.6.2).
  - **Q7.6.1** Should nodes and load jobs hold a weak guard reference and check
    it before building, ingesting, or doing worker work? Status: resolved
    - Answer: yes. `LoadJob` and the graph node each hold a type-erased `Weak`
      to the handle's `Arc<Guard<A>>`; dead iff `Weak::strong_count() == 0`.
    - Reasoning: needs no store access (works on workers); exact and immediate,
      no queue latency.
    - Consequence: use `strong_count`, never `upgrade`, so a check never holds
      the asset alive or makes a worker send the free.
    - Consequence: `Arc<Guard<A>>` is the sole definition of alive; every
      strong holder (handles, `Deps` guards) keeps the asset alive.
    - Consequence: the queued free still releases the store slot.
  - **Q7.6.2** If so, what is the type-erased form stored in the graph and in
    `LoadJob` (`Weak<dyn Any + Send + Sync>`, a shared liveness flag, other)?
    Status: resolved
    - Answer: a newtype wrapping `Weak<dyn Any + Send + Sync>`, downgraded
      from the handle's `Arc<Guard<A>>` (same erasure as `Dep::_guard`,
      `loader.rs:139`), paired with the `ErasedKey`. It exposes only an
      alive check (`strong_count() > 0`); no `upgrade`. The dedup map (D.7)
      keeps a raw `Weak` because it must upgrade to return a handle.
    - Reasoning: no type parameter needed; `Send + Sync`; the newtype
      enforces the no-upgrade rule (Q7.6.1), since an upgrade on a worker
      could make it the last holder and send the free. Lingering cost is only
      the `Arc` allocation; the guard drops (and sends its free) on last
      strong drop.
  - **Q7.6.3** Once a weak check says dead, does the graph remove the node
    then, or still wait for the free to be drained? Status: resolved
    - Answer: remove immediately when a check finds it dead. The free still
      removes it if no check got there first (amends Q7.1).
    - Reasoning: early removal drops `Deps` guards sooner, so dead subtrees
      stop loading and get freed sooner.
    - Rejected: leave removal to free processing, to avoid triggering frees
      inline. Removal only queues frees (processing stays budgeted) and adds
      none; waiting keeps whole dead subtrees passing liveness checks until
      the backlog clears; and ingestion must discard (drop `Deps`) anyway.
      Inline drop cost of retained inputs belongs to Q7.5.3.
    - Consequence: removal is idempotent; processing a free whose node is
      already gone is a no-op (full `ErasedKey` match, Q7.2).
    - Consequence: removal can happen mid-pass (ingestion, topological build);
      the pass must tolerate nodes leaving the dirty/buildable sets and
      dependents lists during iteration. Removed node has no live dependents
      (Q7.1 invariant), so only its deps' lists and the sets change.
- **Q7.7** Can a parse result for a dead asset still create a node and hold
  guards (e.g. the free was not yet drained when the result arrived)? If so,
  what removes that node later? Status: resolved
  - Answer: covered by Q7.1 + Q7.4. Free first, result later: Q7.4 discards
    the result (otherwise the node would leak until seal, since no second free
    comes). Result first, free later: Q7.1 removes the node.
  - Consequence: invariant: every node's asset is either alive or has a free
    still in the channel.

## Q8. Cycle failure behavior

Status: resolved
Source: raised by Claude while building the tree

- **Q8.1** Which asset in a loop fails depends on parse completion order, so
  it varies between runs. Is that acceptable? Status: resolved
  - Answer: accept the timing, stabilize the report. When a cycle is
    detected, every unbuilt member on the found loop fails with `Cycle {
    path }`, all with the same canonical path (rotated to start at the
    smallest identity, ordered by asset path then type; type tie-break by
    `type_name`, per Q10.2). Members already
    built keep their values (only possible via optional edges; Q8.2).
  - Reasoning: a cycle exists only once its last member arrives, so a fixed
    victim would need holding nodes back indefinitely. In required-only
    loops no member can be built yet, so the outcome is fully
    deterministic; one canonical path dedups logs and errors across runs.
  - Rejected: fail only the arriving asset (design doc; error per member
    varies by run); deterministic victim selection (not knowable).
  - Fact: every loop member has a path; path-less assets are never
    deduplicated, so nothing can request them again to close a loop.
  - Consequence: failing a member clears its `DepHolder` (drops dep guards)
    as at seal.
  - Doc: updated (work plan rewrite).
- **Q8.2** What happens to the other assets in the loop when the loop includes
  optional edges, so some members build without the failed one? Is the
  resulting partial state acceptable? Status: resolved
  - Answer: yes. A member built via an optional edge before the loop
    closed keeps its value, so its final state (`Ready` or `Failed`) can
    vary by run. Add `AssetConfig::strict_cycles` (default on in debug
    builds, off in release, overridable): when on, a detected cycle panics
    on the main thread with the canonical path.
  - Reasoning: both outcomes are valid states; the bug is reported
    identically (canonical path, `Cycle` on the closing members); sim does
    not branch on readiness (D.16); the loop is broken either way. Strict
    mode makes the bug impossible to miss in development.
  - Rejected: failing built members (new `Ready → Failed` transition,
    against D.13's never-take-back rule, cascading to consumers); holding
    builds until optional deps are known loop-free (contradicts D.2).
- **Q8.3** A self-dependency (parse of A loads A's own path) is a loop of
  length one. Is it handled by the same rule, or rejected earlier? Status:
  resolved
  - Fact: without special handling, dedup returns A's own handle and
    `require` pushes A's guard into A's own `DepHolder`, a self-reference
    that keeps A alive until ingestion fails it. Generally, holders in a
    loop keep each other alive until detection; detection always fails
    the last-arriving member and clears its holder, breaking the loop.
  - Answer: rejected at declaration. `Deps::require`/`optional` given the
    dependent's own key do not push the guard and mark the `Deps` with a
    self-cycle; at submission the result becomes `Cycle { path: [A] }`
    whatever `parse` returned. `strict_cycles` applies as for any cycle.
    Loader API unchanged; the parse still runs to completion.
  - Reasoning: no self-reference ever forms; same error and handling as
    other cycles.
  - Rejected: panic in `require` (reports as panic, not `Cycle`);
    `require -> Result` (noisy API for a content bug).

## Q9. Build panics

Status: resolved
Source: raised by Claude while building the tree

The design says a panicking build leaves its inputs intact.

- **Q9.1** Are build panics caught (`catch_unwind`), turning into a build
  failure, or do they propagate and take down the main thread? Status:
  resolved
  - Fact: `catch_panic` (`assets/mod.rs:36`) already wraps read
    (`pool.rs:71`), parse (`pool.rs:195`) and build (`registry.rs:268`) in
    `catch_unwind(AssertUnwindSafe(..))`, producing `AssetError::Panicked
    { asset, message }`. `Cargo.toml` does not set `panic = "abort"`.
  - Answer: keep catching in all three stages, in every build; no strict
    mode for panics. A caught panic follows normal failure rules (first
    build `Failed`, rebuild stale, D.13).
  - Reasoning: the panic hook runs before unwinding, so caught panics
    still print message, location and backtrace; propagating would crash
    the game over one asset (worse with hot reload later).
  - Consequence: with `panic = "abort"` loader panics are fatal; document,
    don't design around it.
- **Q9.2** If caught, what unwind-safety requirements does that put on
  loaders and on `Fetch`? Status: resolved
  - Fact: `Loader::build` takes `Parsed` by value today (`loader.rs:33`);
    D.11 changes it to `&Parsed`. Through `&`, only interior mutability can
    be left half-modified; `Mutex` poisons; loader `&self` is shared by all
    assets of its type; `Fetch` only borrows stores immutably.
  - Answer: (1) a panicking build drops its `BuildFn`/`Parsed` and the node
    seals immediately: first build → `Failed`; rebuild → keeps old value,
    stale, sealed. Recovery is `retry`, which re-parses (fresh `Parsed`).
    (2) `Loader` docs require loaders to stay usable after a panic (no lock
    held across panicking code, or recover from poison; `parking_lot` is
    one option). No `UnwindSafe` bound. (3) A `Panicked` parse result is
    ingested as a failure; the asset is final and its holder is cleared.
  - Reasoning: never reuse per-asset data a panic may have touched; the
    system cannot reset shared loader state, so a contract covers it;
    `UnwindSafe` bounds would reject ordinary types (`Arc<wgpu::Device>`).
    Panics are bugs, so losing cheap rebuild after one is acceptable.
  - Consequence: amends D.13 for panics (rebuild panic also seals).
  - Consequence: any asset becoming final (`Ready` sealed or `Failed`)
    clears its `DepHolder`.
  - Doc: updated (work plan rewrite).
- **Q9.3** Are parse panics on workers handled the same way? Status:
  resolved
  - Answer: yes (Q9.1); read and parse panics are caught on workers.

## Q10. Error payloads

Status: resolved
Source: raised by Claude while building the tree

- **Q10.1** What does `AssetError::DependencyFailed` carry (which dep, its
  error, a chain)? Status: resolved
  - Fact: today `DependencyFailed { dependency: AssetLabel, source:
    Arc<AssetError> }` (`errors.rs:16`); no field names the failing asset.
  - Answer: `{ asset: AssetLabel, dependency: AssetLabel, source:
    Arc<AssetError> }`. `asset` is the dependent (new); `source` is the
    dep's stored error, shared. One failed dep is reported: the first in
    declaration order (failure is decided once all required deps are
    settled). The error is a snapshot at failure time.
  - Reasoning: self-describing like other variants; `Arc` chain is free
    under fan-out and reaches the root via `source()`; declaration order
    is deterministic (D.5), so the same content gives the same error;
    retry propagates downward (Q6.2), so stale chains are replaced.
  - Rejected: listing every failed dep (larger errors for a rare case;
    others queryable by status).
  - Doc: updated (work plan rewrite).
- **Q10.2** What does `Cycle { path }` contain: keys, labels, both? Status:
  resolved
  - Answer: `Cycle { path: Arc<[CycleMember]> }`, `CycleMember { path:
    AssetPath, type_name: &'static str, label: AssetLabel }`. One `Arc`
    shared by every member's error. Display: `a.mat (Material) ->
    b.tex (Texture) -> a.mat`; label shown only when it differs from the
    path. Primary consumer is a person (logs, strict-mode panic); tools
    match on path + type.
  - Reasoning: path alone is ambiguous (same path, different types);
    path + type is what the canonical order sorts on.
  - Rejected: keys (unstable across runs, meaningless to people, refer to
    assets being failed).
  - Consequence: amends Q8.1: canonical-order tie-break uses `type_name`,
    not `TypeId` (`TypeId` order varies between builds).
  - Doc: updated (work plan rewrite).
- **Q10.3** How does an app tell why an asset failed when the cause is several
  levels down? Status: resolved
  - Fact: no logging under `src/assets` today; engine uses `tracing`.
  - Answer: (1) `AssetError::root_cause(&self) -> &AssetError` follows
    `DependencyFailed` to the first other variant. (2) The asset system
    logs each root failure once via `tracing` at `warn`, where it is
    recorded: ingested `Read`/`Parse`/`Panicked`, build failure (first or
    stale rebuild), cycle detection (once per cycle, canonical path).
    `DependencyFailed` logged at `debug`. In strict-cycle mode the panic
    replaces the cycle `warn`.
  - Reasoning: one entry per real problem, at the point the error exists;
    no dedup structure needed; apps filter by variant or `root_cause()`.
  - Doc: updated (work plan rewrite).

## Q11. Testing strategy

Status: resolved
Source: raised by Claude while building the tree

- **Q11.1** How are graph scheduling, cascades and sealing tested
  deterministically, given worker threads and a wall-clock budget (injectable
  clock, synchronous worker mode, something else)? Status: resolved
  - Decided (Q4.1): the budget uses an injectable clock.
  - Fact: `Pool::spawn` always starts real I/O and parse threads
    (`pool.rs:25`); `Registry::new` always spawns it; only `store.rs` and
    `ticket.rs` have tests.
  - Answer: tests control worker ordering through a manual pool mode: no
    threads, jobs queued, the test picks and runs jobs on its own thread,
    then calls `process_queued_assets()`. The same registry code runs on
    the real and manual pools. A few end-to-end tests on real threads
    (kick off, wait for all) assert no ordering.
  - Reasoning: the hard cases (late optional dep, cycle closer, drop
    mid-load, priority overtaking, sibling failure) are ordering cases;
    waiting for completion cannot force an interleaving.
  - Rejected: kick-off-and-wait only (cannot hold one result back).
  - **Q11.1.1** At what granularity does the test step jobs: whole job
    (read + parse), or I/O and parse as separate steps? Status: resolved
    - Answer: separate steps. Manual pool mirrors the real queues (I/O
      queue, per-priority parse queues); running an I/O job enqueues its
      parse job. `run_io(&h)`, `run_parse(&h)`; shortcuts `run_load(&h)`
      (both) and `run_all()` (drain).
    - Reasoning: real pool is already two jobs per load; stage boundary
      carries liveness checks, duplicate-on-raise claims, parse-only cap.
  - **Q11.1.2** Does the manual pool apply the real job-selection policy
    (priority queues, claimable slots) so it can be tested, or does the
    test pick jobs only by identity? Status: resolved
    - Fact: real parse workers select with `select_biased!` over
      per-priority channels (`pool.rs:104`).
    - Answer: selection policy moves into a shared thread-free
      `JobQueues` (per-priority I/O and parse queues, claim slots,
      running-parse count; `push`, `next_io`, `next_parse` (skips claimed
      duplicates, `None` at cap), `finish_parse`). Real workers use it
      under `Mutex` + `Condvar`; manual pool calls it directly.
      `JobQueues` is unit-tested directly (priority, duplicates, cap).
      Manual pool offers policy steps (`run_next_io`, `run_next_parse`)
      and by-identity steps (`run_parse(&h)`, still claim-checked).
    - Reasoning: one implementation of the rules in both pools; claims
      and cap are awkward over channels anyway.
    - Consequence: real workers stop using `select_biased!` over
      channels.
  - **Q11.1.3** How does a test drop a handle mid-read or mid-parse, given
    a manually run job runs to completion? Status: resolved
    - Answer: mid-read: a test `ChunkedReader` serving bytes in fixed
      chunks with an `on_chunk(n)` hook; the test moves the last handle
      into the hook and drops it there; the reader counts chunks served.
      Mid-parse: no check exists inside parse (Q7.6.5), so it is tested as
      drop after `run_parse`, before `process_queued_assets()`.
    - Reasoning: drop happens inside the job, so it works on manual and
      real pools; no worker changes.
    - Rejected: chunk-by-chunk manual stepping (`run_io_chunk`): forces a
      resumable I/O job just for tests.
- **Q11.2** Which invariants need dedicated tests (diamond builds once, cycles
  never loop, deps outlive pending builds, seal timing)? Status: resolved
  - Answer: (1) structural invariants in a debug-only
    `Graph::check_invariants()`, called by the test harness after every
    `process_queued_assets()`: sealed nodes hold no `BuildFn`/`Parsed`/
    guards; final assets have empty `DepHolder`; freed nodes have no live
    dependents; every node alive or has a pending free; dedup entries point
    at live or pending-free assets. Cheap ones also `debug_assert!`. (2)
    Dedicated scenario tests (manual pool): diamond builds once; cycles
    (required-only, optional-edge, self); failed rebuild (stale, no
    version bump, no dirtying); deps alive while pending, dropped at seal;
    dead-asset skip at each check point incl. chunked read; priority
    raise and overtaking; forward progress at zero budget (injectable
    clock); build panic (first/rebuild). Added: optional-dep semantics
    (`None` while pending, Ready dirties, `Pending -> Failed` no rebuild);
    duplicate declarations (idempotent, required wins); retry (failed in
    place, stale before/after seal, downward propagation); dedup identity.
    (3) Determinism as a permutation test: same scenario under different
    arrival orders yields identical errors. (4) Logging left incidental
    (one test at most); tolerance rule untestable here (consumer
    contract). `JobQueues` unit tests per Q11.1.2.
  - Reasoning: structural bugs surface in unforeseen interleavings, so
    checking after every step beats one test each.

## Q12. Implementation order

Status: resolved
Source: raised by Claude while building the tree

The design doc's implementation notes list the gaps. This node covers how to
close them.

- **Q12.1** In what order are the gaps closed, and which can land
  independently? Status: resolved
  - Fact: beyond the design doc's gaps, this tree adds: `open()`/chunked
    reader, `JobQueues` + manual pool, liveness `Weak`s and `DepHolder`,
    new dedup key, High/Normal/Low rename (code: Critical/Streaming/Idle),
    `AssetMode`/`GameMode`, error payloads and logging, retry,
    `strict_cycles`. Prerequisites: scenario tests need the manual pool,
    which needs `JobQueues`; the graph needs liveness and `DepHolder`.
  - **Q12.1.1** What must each step leave behind? Status: resolved
    - Answer: every step compiles, passes tests and leaves the engine
      running; unfinished work goes behind the old path or unused until
      the switching step. `12-h-asset-system` acts as the integration
      branch: steps branch off it and merge back at milestones; it is
      merged to `master` as a single commit when done.
    - Reasoning: with `check_invariants()` after every step, a broken
      invariant points at its step and bisect works; avoids one huge
      end-of-branch debug.
    - Consequence: keep the integration branch (or a tag) after the
      squash to `master`, so the step history stays bisectable.
  - **Q12.1.2** What are the milestones, and what does each deliver?
    Status: resolved
    - Answer, in order:
      - M1 test foundation and cancellation plumbing: `JobQueues`
        (priority queues), real workers on it, High/Normal/Low rename;
        manual pool and harness; `AssetReader::open` + chunked reads +
        `ChunkedReader`; liveness `Weak` in `LoadJob` (before read,
        between chunks, before parse).
      - M2 required deps correct: new `Deps`/`Fetch` API, `Descriptor::deps`
        removed, `DepHolder`; `BuildFn: Fn`, `build(&Parsed)`; graph core
        (buildable/fail, topological builds, sealing, liveness at
        ingestion/build, `check_invariants()`); `DependencyFailed`
        payload, `root_cause()`, root-failure logging.
      - M3 identity and lifetime: dedup map (new key), frees through the
        graph, dedup removal on free; cycle detection, canonical `Cycle`,
        self-dependency, `strict_cycles` (cycles need dedup).
      - M4 rebuilds and recovery: optional-dep dirtying, persistent dirty
        set, cascades; versions, staleness, failed-rebuild rules, panic
        seals; `retry`; determinism permutation tests.
      - M5 priority and budget: propagation, claim slots with
        duplicate-on-raise, per-priority result channels; frame budget
        (injectable clock, round-robin phases); `AssetMode`/`GameMode`,
        `SetGameMode`, per-mode parse cap.
    - Reasoning: tests exist before the code they cover; M2 fixes the
      only current correctness bug early; budget is tuning-heavy and
      independent of correctness, so last (unbudgeted until then).
- **Q12.2** Does any of it need to land before the open questions above are
  resolved, or does implementation wait for the whole tree? Status: dropped
  - Reason: moot; every other node is resolved or deferred.

---

## Log

- 2026-12-15 — Tree created. Goal stated. D recorded from the design doc's
  agreed decisions. Q1–Q5 seeded from the design doc's open questions and the
  undecided frame budget proposal. Q6–Q12 raised by Claude.
- 2026-12-15 — Q7 opened for discussion. Added framing facts from the current
  code. Added Q7.5 (chained frees and budget), Q7.6 (undrained frees) and
  Q7.7 (nodes created for dead assets), raised by Claude.
- 2026-12-15 — Q7.1, Q7.2, Q7.4, Q7.7 resolved. Q7.3: cancellation decided;
  Q7.3.1–Q7.3.5 opened on its shape. Q7.5: same-frame chains proposed;
  conflict with D.15 noted; Q7.5.1–Q7.5.3 opened. Q7.6: weak guard liveness
  check raised; Q7.6.1–Q7.6.3 opened.
- 2026-12-15 — Tree compacted to record decision state only; Q7 resumed at
  Q7.6.1.
- 2026-12-18 — Q7.6.4 added and resolved: address dead-asset work now.
  Q7.6.5 opened (which work must be skipped).
- 2026-12-18 — Q7.6.5 resolved: liveness check at read, parse, ingestion,
  build/rebuild. Weak-reference mechanism proposed under Q7.6.1.
- 2026-12-18 — Q7.6.1 resolved: `Weak` in `LoadJob` and graph node, checked
  via `strong_count`.
- 2026-12-18 — Q7.6.3 resolved: dead check removes the node immediately;
  Q7.1 amended to match.
- 2026-12-18 — Q7.6.3 reconsidered; immediate removal kept, deferral to free
  processing recorded as rejected.
- 2026-12-18 — Q7.6.2 resolved: liveness newtype over erased `Weak`, no
  upgrade; dedup map keeps raw `Weak`. Q7.6 resolved.
- 2026-12-18 — Q7.3.1 resolved by Q7.6.5.
- 2026-12-18 — Q7.3.5 resolved: cancelled jobs submit nothing.
- 2026-12-18 — Q7.3.2 split: fan-out must be stopped now (Q7.3.6 opened); worker time deferred (Q7.3.7).
- 2026-12-18 — Q7.3.6 resolved: dependent's guard owns dep guards via
  `DepHolder`; `require` takes handles by value. D.4 amended; Q7.6.1
  no-upgrade exception for `DepHolder`. Q7.3.6.1 opened. Q7.3.2 resolved.
- 2026-12-18 — Q7.3.6.1 deferred to a follow-up hot-reload design; hot reload stays a non-goal.
- 2026-12-18 — Q7.3.3 resolved: Read-based `AssetReader::open`, liveness checked between chunks.
- 2026-12-18 — Q7.3.4: explicit cancellation decided; Q7.3.4.1–Q7.3.4.4 opened on its semantics.
- 2026-12-18 — Q7.3.4 reversed and resolved: dropping handles is the only cancel; Q7.3.4.1–Q7.3.4.4 dropped.
- 2026-12-18 — Q7.3 resolved (all children resolved or deferred).
- 2026-12-18 — Q7.5.1, Q7.5.2 resolved: chains may span frames; frees budgeted (D.15 unchanged).
- 2026-12-18 — Q7.5.3 resolved: one free = one budgeted item. Q7.5 and Q7 resolved.
- 2026-12-18 — Q4.1 resolved: time-based budget checked between items, injectable clock.
- 2026-12-18 — Q4.2 deferred until profiling. Q4.3 resolved: round-robin phase interleaving, rotating first item. Q4.4 resolved by Q4.3.
- 2026-12-18 — Q4.5 resolved: ingestion budgeted like other phases.
- 2026-12-18 — Q4.6 resolved: game-selected mode, per-mode (share, floor) in AssetConfig, platform computes budget per frame. Q4.8, Q4.9, Q1.9 opened.
- 2026-12-18 — Q4.7 deferred: cycle search cost acceptable until profiling.
- 2026-12-18 — Q4.8: AssetMode {Throttled, Balanced, Eager} and engine GameMode {Waiting, Quiet, Playing} with default mapping decided; Q4.8.1–Q4.8.3 opened; Q4.8.4 (GameMode engine design) deferred.
- 2026-12-18 — Q4.8.1 resolved: relative floors, defaults 10/3, 35/6, 85/25. Item-measured floor recorded under Q4.2 as an alternative.
- 2026-12-18 — Q4.8.2 resolved: GameMode in EngineConfig (default Quiet), SetGameMode command, registry holds mapped AssetMode.
- 2026-12-18 — Q4.8.3 resolved: fixed mapping, tunable AssetMode params. Q4.8 resolved.
- 2026-12-18 — Q4.9 resolved: per-mode parse concurrency cap (50/75/100%). Q4 resolved (Q4.2, Q4.7 deferred).
- 2026-12-18 — Q1.1 resolved: High/Normal/Low, strict relative order at every stage. Q1.6, Q1.8, Q1.9 resolved by it. Q1.7 decided in principle; Q1.7.1, Q1.7.2 opened.
- 2026-12-18 — Q1.2 resolved: required deps raised to highest requester/waiting dependent, sticky; Q1.2.1, Q1.2.2 opened. Q1.3 resolved by Q1.2.
- 2026-12-18 — Q1.2.1 resolved: per-asset atomic priority in guard metadata, iterative fetch_max raise along required edges, rule applied in Deps::require.
- 2026-12-18 — Q1.2.2 resolved: claimable job slots with duplicate-on-raise; per-priority I/O queues. Q1.2 resolved.
- 2026-12-18 — Q1.7.2 resolved: per-priority result channels as an Ingest slot stage.
- 2026-12-18 — Q1.7.1 resolved: priority wins over topological order across levels (accept double build on optional edges). Q1.7 resolved.
- 2026-12-18 — Q1.4 resolved: rebuilds at each asset's own priority.
- 2026-12-18 — Q1.5 deferred (no use case for lowering). Q1 resolved.
- 2026-12-18 — Q6.1 resolved: dedup key adds descriptor type and a required 128-bit descriptor identity hash. D.7 amended.
- 2026-12-18 — Q6.2 resolved: load returns failed asset; explicit in-place retry(desc, priority) with downward propagation via retry parses.
- 2026-12-18 — Q6.3 resolved: dedup entry removed when its free is processed, if still pointing at the freed asset.
- 2026-12-18 — Q6.4 resolved: single critical section per request; atomic status CAS for retry. Q6.5 opened.
- 2026-12-18 — Q6.5 resolved: metadata status overrides store in the phase helper. Q6 resolved.
- 2026-12-18 — Q3.1, Q3.2 resolved: Registry::stale query returning the stored rebuild error.
- 2026-12-18 — Q3.3 resolved: staleness is not transitive.
- 2026-12-18 — Q3.4 resolved: retry extended to stale assets (rebuild before seal, re-parse after). Q3 resolved. Q5.2 resolved by Q3.4.
- 2026-12-18 — Q5.1 resolved: stale until app retries. Q5 resolved.
- 2026-12-18 — Q8.1 resolved: fail all unbuilt loop members with one canonical Cycle path.
- 2026-12-18 — Q8.2 resolved: accept timing-dependent outcome for optional-edge loops; strict_cycles debug setting.
- 2026-12-18 — Q8.3 resolved: self-dependency recorded in Deps, fails with Cycle at submission. Q8 resolved.
- 2026-12-18 — Q9.1, Q9.3 resolved: keep catching panics in read, parse, build.
- 2026-12-18 — Q9.2 resolved: panicking build drops inputs and seals; loader usable-after-panic contract. D.13 amended. Q9 resolved.
- 2026-12-18 — Q2.1 resolved: accept mixed views during cascades, with tolerance rule. Q2.2 deferred to hot-reload design. Q2 resolved.
- 2026-12-18 — Q10.1 resolved: DependencyFailed carries dependent, dep, shared source chain; first failed dep in declaration order.
- 2026-12-18 — Q10.2 resolved: Cycle path is shared slice of (path, type_name, label). Q8.1 tie-break amended to type_name.
- 2026-12-18 — Q10.3 resolved: root_cause() helper; root failures logged once at warn, DependencyFailed at debug. Q10 resolved.
- 2026-12-18 — Q11.1: manual pool mode for ordering control decided; Q11.1.1–Q11.1.3 opened.
- 2026-12-18 — Q11.1.1 resolved: separate I/O and parse steps with run_load/run_all shortcuts.
- 2026-12-18 — Q11.1.2 resolved: shared JobQueues policy, unit-tested; manual pool steps by policy or identity.
- 2026-12-18 — Q11.1.3 resolved: ChunkedReader on_chunk hook; mid-parse tested via drop before ingestion. Q11.1 resolved.
- 2026-12-18 — Q11.2 resolved: check_invariants after every step; scenario tests per behaviour; permutation determinism test. Q11 resolved.
- 2026-12-18 — Q12.2 dropped (moot). Q12.1.1 resolved: green steps; 12-h-asset-system as integration branch, squashed to master when done. Q12.1.2 opened.
- 2026-12-18 — Q12.1.2 resolved: five milestones M1–M5. Q12.1 and Q12 resolved.
- 2026-12-18 — Design doc rewritten as an M1–M5 work plan; all Doc marks updated.
- 2026-12-18 — Tree complete: no open nodes.
- 2026-12-18 — Q7.3.6.2 added and resolved: typed tokens by value, Fetch::handle for build-time strong handles. Q3.4.1 added and resolved: stale retry via RetryRequest channel carrying the job. Design doc M2.3, M4.5, M5.5 updated.
