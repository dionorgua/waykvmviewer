# Implementation guidelines

## Scope and references

- `src/` contains the active Rust implementation; `docs/` contains maintained
  project documentation.
- External reference checkouts, when present, live in `external/`, one directory
  per git repository. They are optional, read-only, and may be absent. It is fine
  to use them to investigate behavior and hardware constraints; do not modify them
  or make the Rust implementation, builds, or tests depend on them.
- Keep essential requirements, protocol facts, and verified hardware constraints
  in `docs/` so implementation does not require these local references.
- Keep `docs/` reference-style: protocol, hardware, and design facts. Do not add
  dated observation logs, user/agent verification notes, or local checkout paths.
  Use public upstream URLs for external references.
- Build a fresh Rust implementation. Reference implementations, when present
  locally, are read-only references, not application modules or dependencies.
- Keep reference folders out of Cargo workspace members, targets, examples,
  build scripts, and tests. Do not link or compile reference code.
- Use references to understand behavior and hardware constraints. Do not
  translate files, classes, callbacks, or ownership patterns line by line.
- Preserve verified protocol behavior, packet examples, ordering requirements,
  and firmware quirks. Distinguish measured behavior from hypotheses and proposals.
- Read relevant project documentation before changing behavior. If requirements
  or protocol semantics are unclear or contradictory, ask for clarification.
  Resolve routine Rust implementation choices independently.
- Keep `docs/DESIGN.md` high level: application behavior, responsibility boundaries,
  and major architectural decisions. Do not add implementation details such as
  Rust types, function signatures, library APIs, enumeration filters, or code
  walkthroughs. Routine implementation choices do not require documentation updates.
- Explicitly ask for approval before changing `docs/DESIGN.md`, stating what
  high-level decision needs recording and why. Approval to implement code is not
  approval to update documentation. Warn if the implementation conflicts with
  `docs/DESIGN.md`; do not silently change the document to resolve the conflict.
- Put verified hardware and protocol facts in the relevant reference documents,
  rather than expanding `docs/DESIGN.md`. C++-specific structure in reference
  documents is not a required Rust architecture.

### CLI documentation

- Keep `docs/CLI.md` focused on using the command line: options, accepted
  values, defaults, selector syntax, capture-mode rules, practical examples,
  and behavior that affects a user's configuration choices.
- Update it whenever those user-visible contracts change. An internal change
  alone does not require a CLI documentation update.
- Explain shared rules once; document only exceptions in option-specific
  sections. Avoid repeating the same examples in multiple sections.
- Link to UI, installation, hardware, protocol, and design documents rather
  than duplicating their content. Exclude implementation walkthroughs,
  processing internals, exhaustive log-field descriptions, and future plans.
- Before adding detail, ask whether it helps a user choose an option,
  predict its effect, or resolve a CLI problem. Otherwise, omit it or put it
  in the appropriate reference document.

## Idiomatic Rust

- Use stable Rust and latest edition for new crates. Respect any declared minimum
  supported Rust version; ask before raising it.
- Format with rustfmt (`cargo fmt`). Follow standard Rust naming.
- Prefer clear, small functions and modules. Keep architecture proportional to
  the implemented features; avoid speculative abstractions.
- Use enums, structs, newtypes, pattern matching, Option, and Result to express
  domain concepts and valid states. Avoid string-based commands and boolean flags
  whose combinations represent different states.
- Use ownership and borrowing to make resource lifetimes explicit. Prefer owned
  resources and automatic cleanup over manual allocation or raw handles.
- Prefer concrete types. Introduce traits where alternate implementations or
  meaningful testing seams need them; do not recreate C++ class hierarchies.
- Avoid cloning just to bypass borrow-checker errors. Use Clone, Arc, Mutex, and
  interior mutability when their ownership or sharing semantics are appropriate.
- Propagate recoverable failures with Result and useful context. Keep errors
  typed where callers must distinguish timeout, disconnect, rejection, etc.
- Avoid unwrap, expect, and panics for device input, user input, and runtime
  failures. They are acceptable in tests or for a documented internal invariant.
- Avoid copy/paste and code duplication, including in tests. Before adding similar
  code, look for existing behavior to reuse. Prefer refactoring shared logic into
  a small function, type, or module over copying it and making local changes.
  Keep abstractions focused on actual shared behavior. Refactor within the
  authorized scope; ask before materially changing scope or public contracts.
- Use the `log` crate for logging and `debug!` for noisy per-frame or
  per-mouse-move output.

## Safety and dependencies

- Do not introduce unsafe code in new application or library code. Add
  `#![forbid(unsafe_code)]` to new crate roots. This restriction applies to our
  code, not the internals of approved dependencies.
- Prefer maintained safe bindings for native libraries and operating-system APIs.
  Do not bypass this rule with handwritten FFI or a C/C++ shim.
- If a required feature cannot be implemented through safe APIs, explain the gap
  and ask for approval before changing the safety policy. Any approved exception
  must be isolated behind a safe interface with documented safety invariants.
- Ask before adding a dependency, including development/build dependencies.
  Approval for existing PoC dependencies does not automatically cover new ones.
  Do not substitute a custom workaround for a dependency awaiting approval.

## Device access and concurrency

- Keep protocol encoding/parsing and input policy separate from device I/O.
- Give each controller connection one owner and serialize its transactions.
  Keep blocking device operations off the Wayland/input thread.
- Start with synchronous device code and ordinary threads where appropriate.
  Introduce async execution only for a concrete requirement.
- Bound buffers, queues, retries, and transaction durations. Preserve input
  transitions and invalidate stale queued input after connection failure.
- Do not equate opening a port with readiness, or a serial ACK with target input
  delivery. Do not replay commands with uncertain side effects on reconnect.
- Preserve Linux/Wayland-only windowing without UI toolkits. Let GStreamer own
  video processing; verify buffer import before claiming zero copy.

## Verification

- Use the IDE integration when available; otherwise run the Cargo commands
  directly. Report any limitation before using a fallback.
- For Rust code changes, run the applicable Cargo checks from the active project:
  `cargo fmt --all -- --check`, `cargo build --workspace`,
  `cargo test --workspace`, and
  `cargo clippy --workspace --all-targets -- -D warnings`.
  Reference projects must not be included in these checks.
- Check IDE diagnostics, including INFO-level findings. Fix actionable findings;
  explain intentional exceptions. Do not silence warnings broadly to pass checks.
- Add meaningful tests for protocol/state/policy changes. Use fake transports
  and controllable clocks where useful; tests should not require attached hardware
  or arbitrary sleeps. Documentation-only changes do not require a build.
- Keep hardware checks separate and explicit. Report what was actually verified,
  including connection reliability and observed target delivery. Unit tests and
  successful compilation do not establish hardware correctness.

## Test organization

- Place unit tests beside the implementation in the same source file, inside a
  `#[cfg(test)] mod tests`. Unit tests must run without attached hardware or
  manual interaction.
- Place hardware integration tests under `tests/`. Group automatic hardware
  tests in nested `hardware::automatic` modules and interactive hardware tests
  in nested `hardware::interactive` modules so full test names can be filtered.
- Mark every hardware test with `#[ignore = "..."]`, describing the required
  hardware and, where applicable, manual actions. Normal `cargo test --workspace`
  must skip both hardware groups. Ignored tests are still compiled.
- Automatic hardware tests require physically connected hardware but no manual
  interaction. Interactive hardware tests may prompt for cable unplug/replug or
  other manual actions. Keep device waits bounded and show prompts immediately.
- Explicitly selected hardware tests must fail with a useful diagnostic if
  required hardware or permissions are missing; do not silently pass or skip.
- Run hardware tests serially to avoid competing for the same device. Use these
  commands from the active project:
  - Automatic: `cargo test --workspace hardware::automatic:: -- --ignored --test-threads=1`
  - Interactive: `cargo test --workspace hardware::interactive:: -- --ignored --test-threads=1 --nocapture`
  - Both groups: `cargo test --workspace hardware:: -- --ignored --test-threads=1 --nocapture`
- Use Rust's built-in test attributes and module-name filters for these groups;
  no custom test framework is needed.
