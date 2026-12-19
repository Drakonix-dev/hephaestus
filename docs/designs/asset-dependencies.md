# Asset dependencies: work plan

Updated: 2026-12-18. Decisions and their reasoning live in
[the decision tree](../trees/asset-dependencies.md) (node IDs like `Q7.3.6`
point there). This file lists only the work.

## How to use this doc

- Work top to bottom. Milestones (M1–M5) are in dependency order, and the
  steps inside each one are too.
- **Every step is green:** it compiles, `cargo test` passes and the engine
  runs. If a change can't be finished in one step, keep it behind the old
  path or leave it unused until the step that switches over.
- **Branching:** `12-h-asset-system` is the integration branch. Branch each
  step (or a few steps) off it and merge back. When M5 is done, merge the
  integration branch into `master` as a single squashed commit. Keep the
  integration branch, or tag it, so its step history stays bisectable.
- Each step ends with **Done when**. Don't move on until those tests exist
  and pass.
- From M2 on, every registry test goes through the test harness (M1.4). The
  harness calls `check_invariants()` (M2.5) after each step.

## Rules that apply to every step

- **One phase helper.** All reads of an asset's phase or state go through a
  single helper, never through store state directly. That covers public
  getters, status, required-dep checks, `is_final`, `stale` and `version`.
  The helper combines store state, graph membership and (from M4) the
  metadata `status` atomic.
- **Liveness checks never call `upgrade()` on an asset's `Weak`.** Only
  `strong_count()` is allowed. If an upgrade on a worker made that worker the
  last holder, the worker would drop the guard and send the free. The one
  allowed upgrade is the `Weak` to the dependency holder (M2.2).
- **The asset graph is main-thread only** and is mutated only inside
  `process_queued_assets`. No locks.
- **Passes tolerate removal mid-iteration.** A node can leave the graph while
  ingestion or a build pass is running (a liveness check found it dead, or a
  free was processed). Iterate over a worklist of keys and skip keys that are
  gone. Never hold an iterator over a set you mutate. In Rust, the borrow
  checker rejects mutating a `HashMap` while iterating over it anyway, so
  collect the keys into a `Vec`/`VecDeque` first.
- **Simulation code must not branch on asset readiness, staleness or
  version** (ADR 0001). Document this on every public query that exposes
  them.
- **Determinism of reports:** the same content must produce the same errors
  whatever the arrival order. Anything that picks "the first" item picks it
  in declaration order (not `HashMap` order) or in canonical order.

---

## M1: Test foundation and cancellation plumbing

Delivers deterministic tests of the existing load path, and dead loads
cancelled on workers. No dependency behaviour changes yet.

### M1.1 Rename `Priority`

- In `pool.rs`, change `Priority { Critical, Idle, Streaming }` to
  `Priority { High, Normal, Low }`, declared in service order.
- Derive `Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default`
  and mark `Normal` with `#[default]` (the attribute on a variant picks the
  `Default` value). With `Ord` derived, `High < Normal < Low` follows
  declaration order. Write a `const fn index(self) -> usize` rather than
  scattering `as usize`.
- Update the `select_biased!` arms and every caller: the renderer loaders in
  `src/renderer/` and `src/lib.rs`.
- The promise to document on the type: strict relative order at every
  queued stage, no latency promise, and it never bypasses the budget.
  Priority decides *which* work goes first; the asset mode (M5) decides *how
  much* time assets get.
- **Done when:** it compiles and existing tests pass.

### M1.2 Extract `JobQueues` (no threads)

- New file `src/assets/queues.rs`. Make it generic over the job type,
  `JobQueues<J>`, so tests can push plain integers or strings.
- State: per-priority I/O queues and per-priority parse queues, each a
  `[VecDeque<J>; 3]`, indexed by `Priority::index`. Build the arrays with
  `std::array::from_fn(|_| VecDeque::new())`, since `VecDeque` isn't `Copy`
  and `[x; 3]` won't compile.
- Methods: `push_io(p, job)`, `push_parse(p, job)`, `next_io() -> Option<J>`
  and `next_parse() -> Option<J>`. The `next_*` methods take from the highest
  non-empty priority, FIFO within a level.
- Claim slots and the parse concurrency cap arrive in M5. Don't build them
  now.
- **Done when:** unit tests cover strict priority order, FIFO within a level,
  and `None` when empty.

### M1.3 Run the real workers on `JobQueues`

- Replace the crossbeam job channels and `select_biased!` in `Pool` with one
  shared state: `Arc<(Mutex<State>, Condvar, Condvar)>`, where `State` holds
  `JobQueues<Job>` plus `stopping: bool`. Use one condvar for I/O workers and
  one for parse workers.
  - A `Condvar` is Go's `sync.Cond`: `wait(guard)` atomically releases the
    mutex and sleeps. Always wait in a loop:
    `while state.next_x().is_none() && !state.stopping { guard = cv.wait(guard)... }`.
    Spurious wakeups happen.
- Worker loop: lock, wait until a job is available or `stopping`, take the
  job, **drop the lock**, then run the job. Never run a job while holding the
  lock.
- `Pool::submit` pushes to the I/O or parse queue and calls `notify_one` on
  that condvar. When an I/O job finishes it pushes the parse job and notifies
  the parse condvar.
- Shutdown: `Workers::drop` sets `stopping = true`, calls `notify_all` on
  both condvars, then joins. This replaces the `stop` channel. Keep the
  existing "stop before join" ordering comment.
- Poisoning: jobs already run inside `catch_panic` and outside the lock, so a
  poisoned mutex means a bug in `JobQueues` itself. `lock().expect(...)` is
  fine.
- The results channel (`qtx`) and the free channel (`ftx`) stay crossbeam.
- **Done when:** the engine runs and loads assets as before, and the existing
  tests pass.

### M1.4 Manual pool mode and test harness

- Give `Pool` a mode: threaded (spawns workers, as in M1.3) or manual (no
  threads, jobs just sit in `JobQueues`). Make `Registry::new_manual(cfg)`
  `#[cfg(test)]` so it isn't compiled into normal builds.
- Queue entries must carry the asset's `ErasedKey` so a test can find a
  job by handle.
- Test-only stepping methods (all on the test thread):
  - `run_io(&handle)` runs that asset's I/O job, which pushes its parse job;
  - `run_parse(&handle)` runs that asset's parse job, which sends its result;
  - `run_load(&handle)` does both;
  - `run_next_io()` / `run_next_parse()` run whatever the policy picks next;
  - `run_all()` drains both stages until empty.
  - By-identity steps still go through the same take/claim path as the real
    pool (that matters once claims exist in M5).
- New module `src/assets/testing.rs`, declared as `#[cfg(test)] mod testing;`
  in `mod.rs`, holding:
  - test asset types and a configurable test loader whose parse and build
    behaviour (ok, error, panic, declare these deps) is set per descriptor.
    It counts parses and builds with `Arc<AtomicUsize>` so tests can assert
    "built once".
  - `Harness`: owns a manual `Registry`, records every handle it hands out,
    and has `step()`, which calls `process_queued_assets()` and then (from
    M2.5) `check_invariants()`. Tests call `harness.step()`, never
    `process_queued_assets()` directly, so the budget argument added in M5
    only changes the harness.
- Use in-crate `#[cfg(test)] mod tests` modules rather than `tests/`
  integration tests: the internals are `pub(super)`, and integration tests
  only see the public API.
- First registry tests: inline asset becomes `Ready`; read error, parse error
  and parse panic each become `Failed` with the right `AssetError` variant.
- **Done when:** those tests pass, and a couple of end-to-end tests on the
  real threaded pool (load, wait until not `Pending` with a timeout, assert
  the outcome) also pass. The threaded tests assert no ordering.

### M1.5 Streaming reads: `AssetReader::open`

- In `reader.rs`, change `AssetReader::read(&self, path) -> io::Result<Bytes>`
  to `open(&self, path) -> io::Result<AssetSource>`, where `AssetSource`
  holds `reader: Box<dyn Read + Send>` and `size: Option<u64>`.
  `FileReader` sets `size` from `File::metadata()`.
- In `Route::resolve`/the I/O job, read in fixed chunks (64 KiB is a fine
  start) into a `BytesMut::with_capacity(size or one chunk)`, then
  `.freeze()` into `Bytes` at the end.
  - `Read::read` can return fewer bytes than asked; `Ok(0)` means EOF;
    retry on `ErrorKind::Interrupted`.
  - Dropping the `Box<dyn Read>` closes the file.
- Add a `ChunkedReader` to `testing.rs`. It serves given bytes in fixed
  chunks, calls an `on_chunk: Box<dyn FnMut(usize) + Send>` hook after
  serving each chunk, and counts chunks served in an `Arc<AtomicUsize>`.
  Register it under a `test` scheme.
- Non-streamable readers (mmap, whole-entry decompression) can return one
  chunk. They just can't be cancelled mid-read. Document that on the trait.
- **Done when:** existing loads still work; a test asserts a multi-chunk file
  arrives intact; a test asserts that a size-less source works.

### M1.6 Liveness in `LoadJob`

- New newtype `Liveness { weak: Weak<dyn Any + Send + Sync>, key: ErasedKey }`
  with only `is_alive() -> bool` (`strong_count() > 0`). **No method that
  upgrades.** The newtype exists to enforce that rule.
  - Create it in `Shared::load` with
    `let weak: Weak<dyn Any + Send + Sync> = Arc::downgrade(&handle.0);`.
    Rust coerces `Weak<Guard<A>>` to the trait-object `Weak` automatically
    when the target type is written out.
- Add `liveness` to `LoadJob`. Check it:
  - before the read starts;
  - between every chunk;
  - before parse starts.
- If dead, return without calling `submit`: drop the job and send nothing.
  The asset disappears when its free is processed.
- **Done when:** these tests pass.
  - Drop the handle before `run_io`: 0 chunks read, no parse, nothing
    submitted, slot freed after `step()`.
  - Drop it in `on_chunk(1)`: exactly 2 chunks served, no parse.
  - Drop it between `run_io` and `run_parse`: parse count 0.

**M1 complete:** merge into the integration branch.

---

## M2: Required dependencies are correct

Fixes today's bug: builds run on arrival even when a required dep is still
`Pending`. After M2, no build ever sees a pending required dep, and a
diamond builds once. Optional deps are read as `None`/`Some` at build time,
but a late optional dep doesn't trigger a rebuild until M4.

### M2.1 Error payloads

- In `errors.rs`, `DependencyFailed` becomes
  `{ asset: AssetLabel, dependency: AssetLabel, source: Arc<AssetError> }`.
  `asset` is the dependent; `source` is the dep's stored error, shared (clone
  the `Arc`, don't copy the error). Display: `{asset}: dependency
  {dependency} failed`.
- Add `AssetError::root_cause(&self) -> &AssetError`. It follows
  `DependencyFailed.source` in a loop until it reaches any other variant.
- Keep `UnknownDependency` as an invariant error only: a token from a
  different `Deps` still type-checks.
- **Done when:** a unit test covers `root_cause` on a three-level chain and
  on a non-dependency error.

### M2.2 Asset metadata and the dependency holder

- In `store.rs`, give `Guard<A>` an `Arc<AssetMeta>`. `AssetMeta` is the
  per-asset block other milestones extend (dedup key in M3, `status` in M4,
  `priority` and `queued` in M5). For now it holds
  `holder: Mutex<Vec<(DepKind, Arc<dyn ErasedGuard>)>>`.
  - `ErasedGuard` is a small object-safe trait implemented by `Guard<A>`,
    with `meta()` and `key() -> ErasedKey`. It lets a holder reach each
    child's metadata without knowing `A`. "Object-safe" means no generic
    methods and no `Self` by value, so `dyn ErasedGuard` is allowed.
- **The dependent's guard owns its dependency guards.** When the last handle
  to a dependent drops, its holder drops and all its dep guards go with it,
  even mid-parse. That is how a dead parse stops fanning out.
- `Deps` (M2.3) holds only a `Weak<AssetMeta>` to the dependent's metadata.
  This is the one allowed upgrade: briefly upgrade to push a guard. If the
  upgrade fails, the dependent is dead, so drop the guard immediately.
- Add `clear_holder()`. Call it whenever an asset becomes final (Ready and
  sealed, or Failed). It takes the `Vec` out under the lock, then drops it
  after releasing the lock, because dropping guards sends frees.
- **Done when:** a unit test shows that dropping a dependent's last handle
  frees a dep that only the holder kept alive.

### M2.3 New `Deps` / `Fetch` API, remove `Descriptor::deps`

- Tokens: `Required<A>(Key<A>)` and `Optional<A>(Key<A>)`, both `Copy`.
  Implement `Clone`/`Copy` by hand, as `Key<A>` already does, because
  `#[derive(Copy)]` would require `A: Copy`. Only `Deps` can mint them.
- `Deps` methods (in `loader.rs`):
  - `require<A>(&mut self, h: Handle<A>) -> Required<A>`
  - `optional<A>(&mut self, h: Handle<A>) -> Optional<A>`
  - `load_required::<A, D>(desc, priority) -> Result<Required<A>, LoadError>`
  - `load_optional::<A, D>(desc, priority) -> Result<Optional<A>, LoadError>`
  - All of them take handles **by value**, so the holder becomes the sole
    strong owner. A loader that clones a handle into `Parsed` keeps that dep
    alive past seal; document it as misuse. Strong references a built
    value needs are taken at build time via `Fetch::handle` (below).
- `Deps` stores the dependent's `Weak<AssetMeta>`, the dependent's own
  `ErasedKey` (for M3's self-dependency check), a `Requester`, and an
  **ordered** list of `(ErasedKey, DepKind)`.
  - Use a `Vec` plus a small index map, or the `indexmap` crate. `HashMap`
    iteration order is random, and M2.5 needs "first failed dep in
    declaration order".
  - Declaring the same dep twice is idempotent. If it's declared both ways,
    required wins: upgrade the kind in place; don't push a second guard.
- `LoadJob` gets the dependent's `Weak<AssetMeta>` and `ErasedKey` so
  `LoadJob::run` can build the `Deps`.
- `Fetch`:
  - `get<A>(&self, Required<A>) -> &A::Built` is infallible; if it's not
    `Ready`, panic with the invariant message.
  - `get_optional<A>(&self, Optional<A>) -> Option<&A::Built>`: `Pending`
    and `Failed` both read as `None`.
  - `handle<A>(&self, Required<A>) -> Handle<A>` and
    `handle_optional<A>(&self, Optional<A>) -> Option<Handle<A>>` (`Some`
    only when `Ready`) clone the dep's guard out of the dependent's holder.
    Use these when the built value must keep a dep alive for its whole life
    (a material holding its texture): after seal the holder is empty, and
    the loader gave its handle away at `require`. The holder is never empty
    during a build, so `handle` is infallible.
  - Tokens also get `weak() -> WeakHandle<A>` for plain lookups.
  - Drop the separate required/optional maps that hold handles.
- Remove `Descriptor::deps`. Migrate `src/renderer/wgpu/material.rs` and
  `pipeline.rs` (the current users) to declare deps in `parse` and store the
  tokens in `Parsed`.
- **Done when:** the renderer loaders compile and run on the new API; tests
  cover duplicate declarations (idempotent, required wins), an optional dep
  read as `None` while pending, and a dep kept alive after seal only by a
  `Fetch::handle` stored in the built value.

### M2.4 `BuildFn: Fn`, `build(&Parsed)`

- In `loader.rs`, change `BuildFn` to
  `Box<dyn Fn(&Fetch) -> Result<Box<dyn Any>, AssetError> + Send>`.
  `Loader::build` takes `parsed: &Self::Parsed`.
  - `FnOnce` closures may consume what they capture, so they can run only
    once. `Fn` closures only borrow it, so they can run many times. The
    closure in `LoaderCell::parse` must call `self.0.build(&desc, &parsed,
    fetch)`, borrowing instead of moving.
- Migrate all renderer loaders.
- **Done when:** it compiles and the renderer runs.

### M2.5 Graph core

New file `src/assets/graph.rs`, owned by `Registry`.

- **Messages:** replace the `ApplyFn` closure built in
  `Shared::get_submit_fn` (which builds immediately; this is the bug) with a
  data message.
  - `QueuedAsset { key: ErasedKey, liveness, label, deps: Deps, result:
    Result<BuildFn, AssetError>, ops: &'static StoreOps }`.
  - `StoreOps` is a per-asset-type table of plain `fn` pointers (set
    `Ready`, set `Failed`), created from generic functions like
    `fn set_ready<A: Asset>(&mut Stores, ErasedKey, Box<dyn Any>)`. That way
    the main thread can write a typed store from erased data.
    A generic function named with its type (`set_ready::<A>`) coerces to a
    plain `fn` pointer.
- **Node** (one per live, unsealed asset; created at ingestion): its
  `BuildFn`, the ordered `(key, kind)` dep list from `Deps`, its dependents
  (`Vec<ErasedKey>`), its `Liveness`, a `Weak<AssetMeta>` (to clear the
  holder), and its label. Keys are full `ErasedKey`s (type, id and
  generation), so a reused id never matches an old dependent.
- **Ingestion**, for each `QueuedAsset`:
  1. Liveness dead: drop the message, including the `Deps`, which may free
     deps. No node.
  2. `result` is `Err`: store `Failed`, final, `clear_holder()`.
  3. Otherwise create the node, add its key to each dep's dependents list if
     that dep has a node, then evaluate it.
- **Evaluate a node:** it's buildable when every required dep is settled
  (`Ready` or `Failed`, read through the phase helper). A dep with no node
  whose store is `Pending` is still parsing, so it isn't settled. If any
  required dep is `Failed`, fail this node with `DependencyFailed` naming the
  **first failed dep in declaration order**, without building.
- **Build** buildable nodes in topological order. Run a worklist (Kahn's
  algorithm): when a node becomes `Ready` or `Failed`, push its dependents to
  be re-evaluated. Run `build` inside `catch_panic` with a `Fetch` over the
  node's deps.
- **Seal:** a node seals when all its deps (required *and* optional) are
  final. On seal, remove the node (dropping `BuildFn`, `Parsed` and the dep
  list), call `clear_holder()`, and remove its key from its deps' dependents
  lists.
  - Sealing must cascade: when a node becomes final, re-check its
    dependents for sealing.
  - In M2, an optional dep that arrives after its dependent built doesn't
    trigger a rebuild; the dependent simply seals once the dep is final. M4
    adds the rebuild.
- **Removal** (free processed, or liveness check found it dead): remove the
  node, drop its inputs, take it out of any worklist/buildable set, and
  remove its key from its deps' dependents lists.
  - Removal is idempotent; processing a free whose node is already gone is a
    no-op.
  - Check liveness at the start of ingestion and of every build.
- **Phase helper:** `phase(key) -> Phase { Parsing, Waiting, BuiltUnsealed,
  Final }`, derived from store state plus "has a node":
  - `Pending` + no node = Parsing;
  - `Pending` + node = Waiting;
  - not `Pending` + node = BuiltUnsealed;
  - not `Pending` + no node = Final.

  Add public `Registry::is_final(&handle) -> bool`. Public `AssetState` and
  `AssetStatus` are unchanged.
- **`check_invariants()`**, compiled under `#[cfg(any(test,
  debug_assertions))]`. The harness calls it after every step. It checks:
  - every node's liveness is alive (in the harness, `step()` drains the free
    channel fully, so a dead node would be a leak);
  - a node being removed for a free has no live dependents (each live
    dependent holds its guard, so this would mean a holder bug);
  - every dependent key in a dependents list has a node that lists this node
    as a dep;
  - every handle the harness tracked whose asset is final has an empty
    holder.

  Make the cheap checks `debug_assert!`s inline as well.
- **Done when:** these scenario tests pass in the manual harness.
  - A required dep pending: the dependent doesn't build; the dep arrives:
    the dependent builds.
  - A required dep failed: `DependencyFailed` names the first failed dep in
    declaration order, with two failed deps arriving in both orders.
  - A diamond (A → B, C → D) builds D exactly once.
  - A dep whose user handle was dropped stays alive while the dependent is
    pending, and is freed at seal.
  - Dropping a dependent mid-parse frees the deps its parse declared.
  - A result for an already-dead asset creates no node.
  - Removing a node mid-pass doesn't break the pass.
  - Optional dep pending: the dependent builds with `None` and seals once
    the dep is final.

### M2.6 Root-failure logging

- Use `tracing` (already a dependency). Log at `warn` exactly where a root
  failure is recorded:
  - an ingested `Read`/`Parse`/`Panicked` result;
  - a failed build;
  - more points added in M3 (cycles) and M4 (failed rebuilds).
- Log `DependencyFailed` at `debug` only. An optional dep that fails is also
  logged at `debug`, with both labels.
- **Done when:** at most one test, using a capturing subscriber, shows that
  one root failure with three dependents logs one `warn`. Otherwise this is
  covered incidentally.

### M2.7 Loader contract docs

Write doc comments on the `Loader` trait:

- `parse` must be deterministic for the same input bytes, and declare deps
  in a deterministic order.
- Loaders must accept `None` for every optional dep.
- **Stay usable after a panic:** `&self` is shared by every asset of that
  type. Don't hold a lock across code that can panic, or recover from
  poisoning (`parking_lot` mutexes don't poison). No `UnwindSafe` bound is
  required.
- Don't clone dep handles into `Parsed`; store the tokens. If the built
  value needs a dep alive, take it with `Fetch::handle` in `build`.
- **Tolerance rule:** code that reads one asset's data through another (for
  example sprite indices into an atlas) must tolerate mismatches between
  them during a rebuild cascade. Bounds-check, clamp or skip; never panic.
  Game code may briefly see a new dep next to a dependent built from the old
  one.
- With `panic = "abort"`, loader panics are fatal. Document it; don't design
  around it.

**M2 complete:** merge into the integration branch.

---

## M3: Identity and lifetime

Delivers shared assets, safe frees and cycles that fail cleanly. Cycles can
only form through dedup, so the two land together.

### M3.1 Descriptor identity

- Add a **required** method (no default body)
  `Descriptor::identity(&self, h: &mut IdentityHasher)`. In it, each
  descriptor writes the settings that change the built asset. Never write
  the `source`/data or the label.
- `IdentityHasher` is a 128-bit hasher wrapper (xxh3-128, for example the
  `xxhash-rust` crate with the `xxh3` feature). It has `write_u8..u64`,
  `write_str`, `write_bytes`, `write_bool`, and `write_f32`/`write_f64` that
  hash **normalized bits** (`-0.0` → `0.0`, every NaN → one canonical NaN).
  Floats don't implement `Hash` in Rust because `NaN != NaN`, so this is how
  they get into identity.
- The system adds `TypeId` of the asset type, `TypeId` of the descriptor
  type and the path itself; descriptors don't.
- Identity must be deterministic.
- Implement it for every renderer descriptor (`TextureDefinition` writes
  `depth` and `dimension`; `ShaderDefinition` writes `layout`; and so on).
- **Done when:** unit tests show equal settings give equal identities,
  `-0.0`/`0.0` match, and changing a relevant field changes the hash.

### M3.2 Dedup map

- In `Shared`, add `Mutex<HashMap<DedupKey, Weak<dyn Any + Send + Sync>>>`,
  where `DedupKey = (TypeId A, TypeId D, AssetPath, u128)`.
  - This map keeps a raw `Weak` because it must upgrade to hand back a
    handle. That's allowed here: the caller is asking for a strong handle.
  - Recover the typed handle with `Arc::downcast::<Guard<A>>()` on the
    upgraded `Arc<dyn Any + Send + Sync>`.
- Path-less (inline) descriptors are never deduplicated.
- `Shared::load` order:
  1. Resolve the loader, compute the identity and resolve the route
     *before* the lock. Errors insert nothing.
  2. One critical section under the lock: look up. On a hit that upgrades,
     return that handle (M5 adds a priority raise here). On a miss, allocate
     the key, create the guard and metadata, and insert the `Weak`.
  3. Build and submit the job *after* the lock.

  This guarantees at most one live asset per identity, even with workers
  racing.
- Store the `DedupKey` in `AssetMeta` (`None` for path-less assets).
- When a free is processed, remove its dedup entry **only if it still points
  at the freed asset** (compare with `Weak::ptr_eq`, or by `ErasedKey`). A
  newer load of the same identity may already have replaced it.
- An ordinary `load` of an identity whose asset is `Failed` returns the
  failed asset. Recovery is `retry` (M4.5).
- **Done when:** these tests pass.
  - The same descriptor twice gives equal handles.
  - A different descriptor type or identity gives a different asset.
  - Free, then load again, gives a new asset.
  - A stale free doesn't remove a replacement's entry.
  - Inline descriptors are never shared.
  - A threaded end-to-end test: two threads load one path and get the same
    handle.
  - `check_invariants` also checks that every dedup entry points at a live
    asset or one whose free is pending.

### M3.3 Cycle detection

- Add `AssetError::Cycle { path: Arc<[CycleMember]> }` with
  `CycleMember { path: AssetPath, type_name: &'static str, label: AssetLabel }`.
  Display it as `cycle: a.mat (Material) -> b.tex (Texture) -> a.mat`. Show
  the label only when it differs from the path. Every member of a loop has a
  path, because path-less assets can't be re-requested.
- Nodes must now also carry their `AssetPath` and `type_name` for this.
- At ingestion, **before** the node is added, search from the new node's
  deps (required and optional) through nodes in the graph. A dep with no
  node ends that branch (it's unbuilt or sealed, and sealed nodes can't be
  in a loop).
  - Use an iterative DFS with an explicit stack and a parent map to rebuild
    the path. Recursion risks stack overflow on deep chains.
- On finding a loop:
  1. Build the canonical path: rotate it to start at the smallest member,
     ordered by `(path, type_name)`. Use `type_name`, not `TypeId`, because
     `TypeId` order changes between builds.
  2. Create one `Arc<[CycleMember]>`.
  3. Fail **every unbuilt member** on the loop with `Cycle { path }`, all
     sharing that `Arc`: store `Failed`, remove the node, `clear_holder()`,
     and re-evaluate dependents (who get `DependencyFailed` as usual).
  4. Members that already built (only possible through optional edges) keep
     their values.
- **Self-dependency:** in `Deps::require`/`optional`, if the key is the
  dependent's own key, don't push the guard; set a `self_cycle` flag. At
  ingestion, a flagged `Deps` turns the result into
  `Cycle { path: [self] }` whatever `parse` returned. The parse still runs
  to completion.
- Add `AssetConfig::strict_cycles: bool`, defaulting to
  `cfg!(debug_assertions)` (on in debug builds, off in release). When it's
  on, a detected cycle **panics on the main thread** with the canonical path.
  When it's off, log the cycle once at `warn`. Don't do both.
- **Done when:** these tests pass.
  - A required-only 2-loop and 3-loop fail every member with the same path,
    under every arrival order.
  - An optional-edge loop: the already-built member keeps its value.
  - A self-dependency gives `Cycle([A])`.
  - `#[should_panic]` with `strict_cycles` on.
  - Detection never loops: a test with a shared subgraph inside a large
    loop.

**M3 complete:** merge into the integration branch.

---

## M4: Rebuilds and recovery

Delivers rebuilds when optional deps arrive late, stale values when a
rebuild fails, and app-driven recovery with `retry`.

### M4.1 Versions and staleness on store slots

- In `store.rs`, add `version: u64` and `stale: Option<Arc<AssetError>>` to
  `Slot`.
  - `Store::set` with a new `Ready` value swaps in place (same key and
    generation, so handles stay valid), drops the old value immediately,
    bumps `version`, and clears `stale`.
- Public, through the phase helper:
  - `Registry::version(&handle) -> Option<u64>`;
  - `Registry::stale(&handle) -> Option<Arc<AssetError>>`.

  A stale asset is still `Ready`. Staleness isn't transitive: only an asset
  whose own rebuild failed is stale. Document "sim must not branch on this".
- **Done when:** unit tests cover the version bump on swap, the old value
  dropped (`Arc` strong count) and handles still valid.

### M4.2 Dirtying and rebuild cascades

- Add a persistent `dirty: HashSet<ErasedKey>` to the graph. It survives
  across frames.
- When a node's value is **replaced** (not merely when a build was
  attempted), mark dependents dirty:
  - required dependents, always;
  - optional dependents only when what the loader sees changed (the dep
    became `Ready` or stopped being `Ready`).
  - A `Pending → Failed` optional dep changes nothing.
- Build dirty and buildable nodes in topological order. A dirty node waits
  while any of its deps is itself dirty or unbuilt-but-buildable. A diamond
  rebuilds its bottom node once; a node dirtied twice before its turn
  rebuilds once.
- **Failed rebuild:** keep the value, set `stale` to the error, don't bump
  the version, dirty nothing, log at `warn`. A later successful rebuild
  clears `stale`. A stale node still seals once its deps are final.
- **Done when:** these tests pass.
  - An optional dep arriving after the build makes the dependent rebuild
    once.
  - An optional dep `Pending → Failed` causes no rebuild.
  - A diamond rebuild builds the bottom node once.
  - A failed rebuild leaves the asset stale, unchanged in version and value,
    and doesn't rebuild its dependents.
  - A later success clears staleness.

### M4.3 Panicking builds seal

- If a build returns `AssetError::Panicked`, drop the node's `BuildFn` and
  `Parsed` and seal immediately, never reusing inputs a panic may have
  touched:
  - first build: `Failed`;
  - rebuild: keep the old value, stale, sealed.
- A `Panicked` *parse* result is ingested like any failure.
- **Done when:** tests cover a panic on first build and a panic on rebuild
  (stale + sealed, and a later dep change doesn't rebuild it).

### M4.4 Metadata `status` for retry

- Add `status: AtomicU8` to `AssetMeta`, with values `Loading`, `Ready`,
  `Failed`, `Retrying`, `Stale` and `RetryingStale`. The main thread sets it
  after writing the store.
- Phase helper: store `Failed` + status `Retrying` reads as `Pending`.
  A stale asset being retried still reads as `Ready`. The stale `Failed(err)`
  left in the store slot stays hidden behind the helper. This is why nothing
  may bypass the helper.
- When ingesting a retried result, write the store first, then set `status`.

### M4.5 `retry`

- Add `Requester::retry::<A, D>(desc, priority) -> Result<Handle<A>, LoadError>`
  and the same on `Registry`. It resolves identity like `load`, under the
  dedup lock:
  - **Absent:** load normally.
  - **`Pending` or healthy `Ready`:** return it as-is.
  - **`Failed`:** CAS `status` `Failed → Retrying` (`compare_exchange`). Only
    the winner resubmits a load job **for the same key**: back to `Pending`
    in place, and every holder sees it.
  - **Stale:** CAS `Stale → RetryingStale`. The winner prepares the full
    `LoadJob` (descriptor included, `retry: true`) and sends
    `RetryRequest { key, job }` on a new retry channel. It does **not**
    decide between rebuild and re-parse: only the main thread knows whether
    the node has sealed, and it can seal at any moment.
  - The main thread drains the retry channel in `process_queued_assets`
    (its own budgeted phase from M5.5). For each request it checks the
    phase:
    - **still unsealed:** mark the node dirty and drop the job. The rebuild
      uses the retained `BuildFn`, with no re-parse.
    - **sealed:** submit the job, which re-parses in place with the supplied
      descriptor. The holder is empty after seal, so new deps are safe.
    - **dead, or no longer stale:** drop the request and set `status` back
      to match the store.
    - Either way: on success, swap, bump the version, clear `stale` and set
      `status` to `Ready`. On failure, keep the value and stay stale with the
      new error (`status` back to `Stale`).
- **Retry parse:** `LoadJob` carries a `retry: bool`. In a retry parse, the
  `Deps`' own `load_*` calls behave as `retry`, so failed deps are retried in
  place with the descriptors the parse supplies. The flag carries into their
  parses.
  - Propagation is downward only: retrying a dep doesn't retry dependents
    that failed on it. The app retries those.
- **Done when:** these tests pass.
  - A failed asset retried in place keeps its key and its old handles see
    `Pending` then `Ready`.
  - Concurrent retries resubmit once.
  - A retry parse retries a failed dep.
  - Stale before seal rebuilds without a parse (parse count unchanged).
  - Stale after seal re-parses.
  - Stale request racing a seal: send the retry, seal the node before
    `step()`, and assert it re-parsed rather than rebuilt.
  - Retrying a healthy asset is a no-op.

### M4.6 Determinism permutation tests

- Add a harness helper that runs a scenario's results in a given arrival
  order. Run each error-producing scenario under at least the forward and
  reverse orders, and compare the resulting errors with `==` on their
  `Display` output.
  - Scenarios: two failed deps, a cycle, and a nested `DependencyFailed`
    chain.
- **Done when:** identical errors across orders for each scenario.

**M4 complete:** merge into the integration branch.

---

## M5: Priority and budget

Delivers the scheduling policy. Until now everything ran unbudgeted, which
is fine on a development branch.

### M5.1 Per-asset priority and raises

- Add `priority: AtomicU8` to `AssetMeta`, initialised from the requested
  priority. Raise only; never lower.
- `raise(root, p)` is an **iterative worklist**, with no recursion:
  1. Pop an asset.
  2. `fetch_max(p)`; if the old value was already ≥ `p`, skip it.
  3. Otherwise copy its *required* children out of the holder, release the
     lock, then push them.

  Hold one lock at a time; that prevents deadlock between raises going in
  opposite directions. It terminates on shared subgraphs and even on
  undetected loops.
  - Priority is stored as a number, so map `High`/`Normal`/`Low` so that
    "higher urgency = larger number" for `fetch_max`. Note that this is the
    reverse of the derived `Ord`.
- `Deps::require`: first lock the dependent's holder and push the guard,
  *then* read the dependent's current priority and raise the child. This
  ordering closes the race with a concurrent raise of the dependent.
  `optional` pushes without raising.
- A dedup hit with a higher requested priority raises the existing asset.
- **Done when:** tests show a raise reaches required deps transitively, skips
  optional deps, is sticky, and reaches deps declared after the raise began.

### M5.2 Claimable job slots

- Queue entries become `Arc<JobSlot { stage, job: Mutex<Option<StageJob>> }>`.
  Popping `take()`s the job; on `None` (already claimed), skip and pop again.
  Do this inside `JobQueues::next_*` so both pools get it.
- `AssetMeta.queued: Mutex<Weak<JobSlot>>` points at the currently queued
  stage. When a raise's `fetch_max` succeeds, the raise upgrades `queued` and
  pushes a **duplicate** entry at the new priority. Whichever copy is taken
  first wins.
- When a read completes, the I/O worker stores the parse slot in `queued`,
  *then* reads the current priority and enqueues at that level. That
  store-then-read pairs with the raiser's raise-then-read, so one of them
  always sees the other.
- **Done when:** `JobQueues` unit tests cover a duplicate skipped after
  claim and a raised job overtaking a queued `Low`; a harness test shows a
  raised dep parses before earlier `Low` work.

### M5.3 Priority-ordered ingestion

- Results become a third slot stage (`Ingest`). Send them per priority, as
  `Arc<JobSlot>`. The parse worker stores the slot in `queued`, then reads
  the priority and sends. Raises after sending duplicate the entry, as in
  M5.2.
- The main thread takes its next ingestion item in strict priority order.

### M5.4 Priority-ordered builds

- Pick the highest-priority buildable or dirty node (read its `priority`
  atomic); keep topological order within a level.
- Along required edges there's no conflict, because raises keep a dep ≥ its
  waiting dependents.
- Across levels on an **optional** edge, priority wins: a dirty `High` node
  builds before its dirty `Low` optional dep, then rebuilds when the dep
  changes. That double build is accepted.
- Rebuilds use each asset's own current priority, not the cascade root's.
- **Done when:** tests cover `High` before `Low` among buildable nodes, and
  the optional-edge double build.

### M5.5 Frame budget in `process_queued_assets`

- Change the signature to `process_queued_assets(budget: Duration)`. The
  registry stays timing-agnostic, with an injectable clock:
  `trait Clock { fn elapsed(&self) -> Duration }`.
  - The real implementation wraps `Instant`; the test clock is advanced by
    hand.
  - Return `Duration`, not `Instant`. `Instant` can't be constructed at
    arbitrary values in tests.
- Four phases: frees, retry requests (M4.5), ingestion and builds.
- Interleave the phases round-robin, one item at a time, skipping empty
  ones. Check the clock **between items**. The first item of every frame
  always runs, so forward progress is guaranteed. The phase that goes first
  rotates each frame.
  - Unprocessed frees and results stay in their channels for the next
    frame; the dirty set persists.
- Each free is one item: node removal, dedup removal and the store free,
  including the value drop.
- Update the harness's `step()` to pass `Duration::MAX`, plus a
  `step_with(budget)` variant.
- **Done when:** with the test clock, a zero budget still processes one
  item per frame; a backlog in one phase doesn't starve another; and the
  phase that goes first rotates.

### M5.6 `AssetMode` and the per-frame budget

- `AssetMode { Throttled, Balanced, Eager }` in the asset module.
- `AssetConfig` gets per-mode parameters `(share, floor_share,
  parse_cap_share)`. Defaults:
  - `Throttled`: 10% / 3% / 50%;
  - `Balanced`: 35% / 6% / 75%;
  - `Eager`: 85% / 25% / 100%.

  Also add `uncapped_frame_time` (default 1/60 s). All are overridable.
- `Registry::set_asset_mode(mode)` and `asset_mode()`. The registry holds
  the current mode.
- Platform side (`src/platform/winit.rs`, around the call at line 175):
  - write a **pure function**, unit-tested, computing
    `budget = max(floor_share × T, min(share × T, R))`;
  - `T` is the target frame time from the platform's target rate, or
    `uncapped_frame_time` when uncapped;
  - `R = T − measured sim time − render estimate`, where the render estimate
    is a moving average of recent frames;
  - pass the result to `process_queued_assets`.
- A mode change takes effect on the next frame's budget.

### M5.7 `GameMode` (just enough)

- In the engine: `GameMode { Waiting, Quiet, Playing }`. Starting mode goes
  in `EngineConfig` (`src/config.rs`), default `Quiet`.
- Add `EngineCommand::SetGameMode(GameMode)` (`src/commands.rs`), handled in
  `about_to_wait` (`winit.rs`, near line 230) following the
  `SetPresentMode` pattern.
- Fixed mapping: `Waiting → Eager`, `Quiet → Balanced`,
  `Playing → Throttled`. No override; games tune each `AssetMode`'s
  parameters instead. The platform stores the `GameMode`, maps it and calls
  `set_asset_mode`.
- Nothing else reacts to `GameMode` yet.

### M5.8 Parse concurrency cap

- Add a running-parse count to `JobQueues` and a cap
  `max(1, parse_cap_share × parse_threads)`.
  - `next_parse()` returns `None` at the cap; `finish_parse()` decrements.
  - Threads stay spawned.
- On a mode change, update the cap. Raising it calls `notify_all` on the
  parse condvar. Lowering it never preempts running parses; it takes effect
  as they finish.
- Don't cap I/O threads.
- **Done when:** `JobQueues` unit tests show `next_parse` returns `None` at
  the cap and another job passes after `finish_parse`; a threaded test
  observes no more than the cap running at once.

**M5 complete:** merge into the integration branch. Then squash-merge the
integration branch into `master`, and keep the branch or tag it.

---

## Not in this plan (deferred)

Each item is deferred on purpose. The reopen trigger is in brackets.

- Hot reload, including holding old and new dep sets during a re-parse
  [its own follow-up design].
- Opt-in consistent views across cascades: staging, two read APIs, cascade
  groups [the hot-reload design, or a mixed-view case the tolerance rule
  can't contain].
- Per-loader cost estimation for the budget, and item-measured floors
  [profiling shows overruns from items started late].
- Bounding or incremental cycle search [profiling shows ingestion spikes].
- Lowering priority after a request [a concrete use case].
- Stopping a long dead parse early (loader polling) [dead parses starve a
  queue].
- Broader `GameMode` engine design [another subsystem needs it].
- Asset events (`RebuildFailed`, `Cancelled`, refreshed) [after this plan
  ships; event points are the logging points above].
- A dev option to keep `Parsed` forever for cheap hot reload [hot reload].
