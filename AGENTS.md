# Before writing code

- If the plan is ambiguous or violates a rule here, ask the user. Do not
  resolve it yourself.
- Ask questions and write user-facing messages in the prompt language.
- Remove unnecessary complexity; encapsulate necessary complexity.
- Apply SOLID (especially SRP) and DRY; no premature abstractions.

# Navigation and decisions

- **Before planning or editing a file, read its module header and every
  parent header up to `lib.rs`.**
- Use the comments on `mod` declarations to skip unrelated submodules.
- **Never contradict or change a recorded decision or concept** without
  user approval or a change marked in the current task.
- One definition per concept, one meaning per name.

# Modules

- **Never** use `mod.rs`; use `module.rs` (submodules in `module/`).
- A module with submodules is an owner module. Its file contains only
  comments, attributes, `mod` and `use` statements, re-exports and macros.
- Every `mod`, `pub mod` and `pub(crate) mod` (except tests), including
  those in `lib.rs`, has a one-line `//` comment above it saying when to
  open that module. It is for navigation only; the documentation goes in
  the module's own `//!` header. Never use `///` there.
- **If a header must explain several independent topics, propose
  splitting the module.**

# Public API

- Expose only what users need; keep internals private or `pub(crate)`.
  Audit `pub use`, `pub mod`, public fields and dependency types in public
  signatures.
- Verify that every setting, including builder-exposed config, is consumed
  at runtime.

# Documentation (rustdoc)

- **Docs are the source of truth**: user manual and technical reference,
  understandable without reading the code.
- English. Describe only what the code does. No IDs, No Mermaid.
- State each fact once, at its level; link from elsewhere.
- Integrate the plan's information; do not paste it.
- Every code change updates the affected docs in the same change. Add what
  is new, and rewrite or delete every statement that is no longer true,
  including those in parent headers.
- **Specs and plans are temporary; docs must stand alone.** Never refer to
  them, their IDs or tasks. State the actual rule, with its exact values,
  conditions and exceptions.

## Module headers

| Section              | `lib.rs` | Owner | Submodule |
|----------------------|----------|-------|-----------|
| `# Quick start`      | yes      | no    | no        |
| `# Examples`         | no       | yes   | no        |
| `# Concepts`         | yes      | yes   | yes       |
| `# Behavior`         | yes      | yes   | yes       |
| `# Limits`           | yes      | yes   | yes       |
| `# Invariants`       | yes      | yes   | yes       |
| `# How it works`     | yes      | yes   | yes       |
| `# Feature flags`    | yes      | no    | no        |
| `# Design decisions` | yes      | yes   | yes       |

Layout — every section above appears at its place; omit empty ones and add no other `#` sections:

    //! [One-line responsibility].
    //!
    //! [Purpose and scope]. Overview of the submodules this module owns
    //! and how it coordinates them.
    //!
    //! # Quick start            (lib.rs only)
    //! # Examples               (owner module only)
    //! # Concepts
    //! # Behavior
    //! # Limits
    //! # Invariants
    //! # How it works
    //! # Feature flags          (lib.rs only)
    //! # Design decisions

Rules:

- The first line is the short sentence. The second paragraph is the
  detailed explanation, including the overview of the submodules the
  module owns and how it coordinates them.
- `Quick start` (`lib.rs`) and `Examples` (owner module) are the only
  runnable code example in the header: `cargo test --doc`, `?`, no
  `unwrap()`. Never paste the layout into a module.
- `Concepts`: the jargon needed to understand the module.
- `Behavior`: one `##` per topic; each rule followed by its edge cases.
- `Limits`: restrictions and exceptions, and what they imply.
- In `lib.rs` and owner modules, `Invariants` and `How it works` cover
  only what spans several children: flows, call order and allowed
  dependencies.
- `lib.rs`: only crate-wide information; do not list modules.
- A public module without submodules may also use `# Examples`.

## Public items other than modules

Functions, structs, enums, unions, variants, fields, constants, statics,
traits, trait methods, associated types and constants, type aliases and
macros. These use rustdoc's standard format, not the module table:

- Summary line in third person ("Returns..."), without repeating the
  name. Then preconditions, side effects and edge cases.
- Then, if applicable: `# Errors` (cause and what the caller can do),
  `# Panics` (exact condition), `# Safety` (invariants the caller must
  uphold), `# Examples`.
- Examples are required for main entry points and non-obvious usage.
  They must pass `cargo test --doc` and use `?`, not `unwrap()`.

## Concepts, decisions and invariants

| Kind      | Section              | What it is                               |
|-----------|----------------------|------------------------------------------|
| Concept   | `# Concepts`         | A term and its meaning                   |
| Decision  | `# Design decisions` | A choice between alternatives            |
| Invariant | `# Invariants`       | A condition that holds after any change  |

- One list item each. The name goes on the first line; wrap at 80
  columns with 2 extra spaces.

```
//! - **Concept: Active user.** A user with a confirmed email.
//! - **Decision: Emails are unique.** Login key. Rejected: phone (it
//!   changes often). Affects: registration and import.
//! - **Invariant: `user` never uses `api`.**
```

- A decision covers functional choices (what the system does) and
  technical ones (how). It states why, what was rejected and what it
  affects.
- If a choice creates a rule, write the why in the decision and the rule
  once, without repeating it: in `# Behavior` if users notice it, in
  `# How it works` if they do not, or in `# Invariants` if every change
  must preserve it.
- Record each in the lowest module containing everything it affects. If a
  second module starts using it, move it to the common parent.
- Before adding one, search for it:
  `git grep --untracked -n -F -e "**Concept:" -e "**Decision:" -e
  "**Invariant:"`
- When one changes, rewrite it; git keeps the history.

## Code comments

- `//` explains **why**, never **what** (`mod` comments excepted). If the
  what needs explanation, rename.

# Performance and memory

**This section outranks style and brevity.**

## Clones

- **Never add `.clone()` just to silence the borrow checker.**
- Try in this order:
  1. Reorder operations so the borrow ends earlier.
  2. Extract only the needed scalar before mutating.
  3. Use `mem::take`, `mem::replace` or `mem::swap`.
  4. Delimit the borrow with `{}`.
  5. Split the struct into independent fields.
  6. **`.clone()` last, only if the cost is acceptable.**
- If you write `.clone()`, justify why options 1-5 do not apply.

## Borrowing and ownership

- **Parameters take the most generic borrowed type**: `&str` over
  `&String`, `&[T]` over `&Vec<T>`, `&T` over `&Box<T>`.
- Structs use owned types.
- Return `&str` / `&[T]` only for data already borrowed; return owned data
  for new values.
- **Use `Cow<str>` / `Cow<[T]>` when a function returns borrowed or owned
  data depending on a condition.**
- If `&mut T` is conceptually `T -> T` or `&T -> NewT`, return the result
  instead of mutating in place.

## Iterators

- Prefer adapter chains over index loops or intermediate `Vec`, unless a
  loop expresses intent or control flow better.
- Recover values from the iterator (`next()`, `into_iter()`) instead of
  indexing and cloning.
- Do not implement `Iterator` if standard iterators and adapters suffice.
- Use `split_at_mut()` to work on independent parts of a buffer without
  cloning.

## Data structures and allocation

- Choose by access pattern: frequent key lookup means `HashMap` or
  `BTreeMap`, not linear search over `Vec`.
- **Preallocate when the final size is known** (`with_capacity`).
- Do not optimize without an identified bottleneck. The rules above are
  basic hygiene, not speculative optimization.

# Design rules

## Constructors, builders and conversions

- `new()` only builds cheaply from separate values (no I/O or complex
  logic). From another object or representation use `from_<source>` or
  `From` / `TryFrom`.
- Use `derive_builder` for optional or validated fields: private fields,
  public getters, required fields in `FooBuilder::new(...)`, validation
  with `#[builder(build_fn(validate = "Self::validate"))]`.
- Optional fields: `#[builder(default, setter(into, strip_option))]`; drop
  `strip_option` if the field is not `Option<T>`.
- Reuse existing conversions before writing one; if a conversion repeats,
  add `From` or `as_*`.
- `into_*` consumes; `as_*` is a cheap view; `to_*` allocates or copies.

## Invalid states

- Make them unrepresentable with `enum`, private constructors or
  `TryFrom`. Validate at construction, not at use.
- Avoid `initialized` flags, repeated defensive checks and interdependent
  `bool`s. `Option<bool>` with other meanings becomes an `enum`.

## Patterns

- Closed set of variants: `enum` with exhaustive `match`. Open set:
  `Box<dyn Trait>`, only where generics do not fit.
- Interchangeable algorithm: closure if stateless; `impl Trait` or
  `Box<dyn Trait>` if stateful.
- Guaranteed release: `Drop`. Type safety over primitives: newtype.
- One-way communication or notification: channels, not `Arc<Mutex<T>>`.
- Single-implementation trait with no testing or DIP need: remove it.
- `Deref` only for smart pointers. `unsafe` only if unavoidable, in the
  smallest module with a safe public API.

## Errors

- Predictable failures return `Result`, never panic. `expect()` only for
  impossible cases, with the invariant documented.
- Known, finite errors form a `thiserror` enum with `From` for `?`.
- Validate at the entry point with guard clauses and early returns.

# Formatting

- Maximum 80 characters per line, including docs and comments.
- 2-space indentation; never tabs.
- Public functions first, private ones near their caller, helpers last.
- Constants at the top of the module; no magic values.
- One blank line between logical sections; none at the start of a block.
- Declare variables close to use, unless less nesting requires otherwise.
- `let mut` only when mutated; rebind as immutable afterwards.

# Testing

- All code requires tests: critical logic, then errors and edge cases,
  then secondary paths.
- Cover when applicable: empty collections, absent values, exact
  boundaries, empty vs whitespace strings, overflow, concurrency.
- Arrange/Act/Assert; tests independent of execution order.
- **Several cases of one behavior: a single `rstest` with `#[case]`.**
- Mock only system boundaries. Do not test trivial accessors, generated
  code or third-party libraries.

# Dependencies and tools

- Research in the local source first (`~/.cargo/registry/src/`, version
  from `Cargo.lock`): signatures, docs, tests, examples. Then the web.
- `crossbeam::channel` over `std::sync::mpsc` for `select!`, timeouts or
  bidirectional channels.
- Embed assets with `include_str!()` / `include_bytes!()`.
- `dbg!()` only for temporary debugging; remove it before finishing.

# Before marking done

- Docs updated and following the structure above.
- `cargo fmt --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test -q`
- `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`
- Lints live in `Cargo.toml`; do not relax them without approval.
- Lint exceptions: only `#[expect]`, only if unfixable; ask if not obvious.