# hotline-rs

A Rust client, server, and tracker for the Hotline protocols.

- `README.md`: the crates, their status, and how to build them
- `crates/*/README.md`: how to use each crate, and its design. The
  `hotline-daemon` README tells how to run `hls`.
- `plan.md`: open work and known differences from openline
- `HLProtocol.md`: the protocol reference

Put details in those files. Keep this file to rules.

## Writing

Write in ASD-STE100 (Simplified Technical English). Use short
sentences, one idea in each sentence, common words, and the active
voice. This applies to replies, comments, docs, and commit messages.

## Behavior

- openline is the source of truth. Use mhxd to cross-check when
  openline is unclear or silent.
- Name openline or mhxd in each citation in commits, `plan.md`, and
  conversation.
- In a code comment, state the behavior. Name a source only for a
  deliberate divergence.
- Port openline's behavior, not its code. Write idiomatic Rust when
  the result is the same for each input. Keep openline's form only
  where it changes the behavior, such as the order of side effects or
  a boundary.
- Read the code path in openline before you state how openline behaves.
- Record each deliberate difference from openline's behavior in
  `plan.md`, with its reason. Correct a difference that is not safe.
- Ask when a behavior is unclear.

## Changes

- Put a refactor in its own commit: a move, a rename, a reflow, an
  inline or a cleanup. It can be in the same stack as a feature or a
  fix. It does not change the behavior, and its message says why the new
  form is better.
- Each other commit is the smallest change that does all of its task. It
  keeps each line that can stay as it is. It does not edit a test that
  still compiles and still tests the same behavior.
- Show the user the code of each option before you add or change a public
  type, trait or signature. Measure or build a prototype first when that
  helps the choice. A shape that is not public needs no request when you
  are confident that it fits the task. Show it in the report.
- Add a trait, a generic parameter or a helper only when two callers
  use it now.
- Each commit stands alone. It adds no code that only a later commit
  uses, and its message does not name a later commit or a review.
- Fold a fix into the commit that made the problem, when that commit is
  not in `origin/main`. Keep the fix apart when the fold makes the
  commit harder to review.
- Check each claim in a message, a comment or a doc against the code of
  that commit.
- Give a reason for the size of each new dependency. State in the
  message how much it adds to the stripped release program.
- A commit for speed gives a measurement and each loss in its message.
  Measure it again after a rebase onto a change to the same path.
- Do not make a release build slower for style.
- Write test data in its plainest form, as in `vec![1, 2]`.

## Naming

- An `Opcode` or `FieldId` variant is the exact tail of its
  `HLProtocol.md` constant: `myField_UserID` is `UserID`. If
  `HLProtocol.md` has no name, use openline's
  `HotlineClientServerCommon.h`, then mhxd's `HTLC_*`/`HTLS_*`.
- A server handler is `on_` plus the snake_case variant. An `hlc`
  handler of a server request is `apply_` plus the snake_case variant.
  A handler's tests start with the snake_case variant, without `on_` or
  `apply_`. A test of more than one handler starts with the first
  handler.
- A `select!` arm handler is `handle_` plus its event, such as
  `handle_frame`.
- Cite an opcode or field with its decimal value: `myTran_Login` (107).
  In `///` and `//!`, make it a reference link:
  ``[`myTran_Login`]: hotline_proto::Opcode::Login``. Use `crate::`
  inside `hotline-proto`.

## Code

- `hotline-proto` has no I/O and no async.
- Every text conversion uses the connection's `Encoding`.
- `Session` holds per-connection state. `SharedState` holds shared
  state. Do not keep a copy of a fact in both.
- Sessions reach each other only through the `SharedState` channel for
  each recipient. The receiving session filters by privilege
  (`Session::may_receive`).
- The server codec numbers every request that it sends. A reply echoes
  the `id` of its request.
- Put each handler in the `session/` file for its area.
- Check a privilege at the top of its handler, not in the
  `Session::dispatch` `select!` loop.
- Each arm of a `select!` is one expression: a value or a handler
  call. In a loop, each arm gives a `ControlFlow`, and a `match` after
  the `select!` acts on each variant.
- In a loop with a `select!`, pin a timer or a cancellation future
  before the loop, and `reset` the timer. Do not make a new one in an
  arm.
- Use `biased;` where one arm of a `select!` can drop the data that
  another arm has ready. Put the arm with the data first.
- Make a new privilege bit part of a `bitflags!` type, not a lone
  `bool`.
- Prefer named concrete helpers to one generic helper with a trait
  parameter.
- Give a parameter the loosest type that the function uses: a
  reference when the function only reads it, a value when the type is a
  small `Copy` type, and no `self` when the function does not use it.
- Call a function on its receiver, as in `session.send_chat(text)`, not
  `ClientSession::send_chat(session, text)`.
- Put a value that is used once into the expression that uses it. Keep a
  `let` that names an unclear value, holds a `?`, or ends a borrow.
- Do the work that only a failure needs, such as a `format!` for an
  error text, where the failure occurs. Do not do it before each
  success.
- Pass a future as it is. Use an `async` block only to join steps or to
  own what the future borrows, and `move` only when the block must own
  its values.
- After an `.await`, check again each fact that another task can change,
  such as a privilege, a connection or a selection.
- Put a check that each caller needs into the function that they call.
- Give an item the least visibility that its users need. In a program
  crate, write `pub(crate)`, not `pub`.
- Use `saturating_*` only where a clamped value is correct, such as a
  screen size, a capacity hint, a counter, or a comparison. Where a
  value from the wire or a file gives an offset, a length, or the place
  of a write, use `checked_*` and return an error.
- Prefer a method chain, and pass an associated function directly, as
  in `.map(Field::encode)`, when the chain stays easy to read. Add
  `as_ref()` or `copied()` when the function needs a reference or a
  value, as in `meta.as_ref().is_some_and(Metadata::is_dir)`.
- A handler gets its validation from a `SharedState` call. The call
  returns `Result<T, &'static str>`, or `Result<T, Cow<'static, str>>`
  when the error has formatted text. The handler passes the error on
  with `?`, and a privilege check returns its text with `Err(reason)?`.
  `Session::handle` makes the error reply.
- Make a `Cow<'static, str>` error with `?` from a `&'static str` or a
  `String`. Do not write `Cow::Borrowed` or `Cow::Owned` for an error.
- Convert an error with `?`, not with `map_err(E::from)` or `.into()`.
  Return an error with `Err(e)?`. A method chain can go on after a `?`,
  as in `r.pstring()?.into_boxed_str()`. In production code, prefer to
  keep a `?` and its chain out of a call argument, a tuple element, an
  operand and a cast. Bind the value with a `let` first, as in `let
  users = reply.user_list_entries()?; Ok(users)`, or convert it with a
  `map` before the `?`, as in `r.u16().map(usize::from)?`. A tail
  expression that already has the return type of the function stays
  as it is, with no `?`, as in `partial.ok_or_else(|| …)`. Use `map_err`
  only to make a different error, as in `.map_err(io::Error::other)`.
- Each privilege check sends its own text, written at the check, in
  the form "You are not allowed to …". Where openline has its own text
  for a check, the check sends that text. The target checks for
  `/access` and `/0wn` in `console/` use mhxd's message.
- Give each `hotline-proto` type one public path. Put a core type at
  the crate root, and keep its module private. Keep a type that goes
  with the other items of a public module, such as `wire` or `htxf`,
  only in that module.
- List the fields of a message, where it is built, exactly as they are
  sent. No later step removes, adds or skips a field.
- Write each part of a message straight into the buffer that is sent. Do
  not make a `Vec` for each part. Give the buffer its full size at the
  start when that size is known without an encode.
- `hlc` draws the screen again after each key and event. Give a widget
  only the lines on screen, and do not wrap or format the others.
- A fixed-size wire struct has a `LEN` const. Read it with
  `ArrayReader`. Write it with `ArrayWriter`, or `VecWriter` for a
  variable size.
- Give a wire struct `pub` fields when no value of it can break the
  protocol for a caller, as with `TransactionHeader`, which the codec
  never sends. Otherwise keep the fields private, and add a method to
  read each one that a caller needs.
- Convert opcodes with `Opcode::from(v)` and `u16::from(opcode)`.
- Let the compiler infer a const generic when its use fixes the
  value, as in `HlDate::decode(r.take())`. Name it only when nothing
  else does, as in a `take` that skips bytes.
- In a trait impl, write associated types as `Self::Item`.
- Derive `serde` on the domain type. Give one field a custom format
  with a `#[serde(with = "module")]` module, like `news/iso_date.rs`.
- Write a `serde` impl by hand only when a field's format depends on
  another field, or when the stored shape differs from the type, as in
  `news/category.rs`. Derive the other direction when you can. Do not
  add a struct that mirrors the whole type.

## Comments

- Write a `//` comment on one line. A `///` or `//!` comment can be
  longer, but keep it short.
- Start a doc comment with a one-line summary. Add a `# Panics`
  section when the item can panic. Use markdown and no stand-alone
  dashes.
- State each fact once. Leave out "since X" and "not Y" clauses, and
  reasons for a signature's shape. Put the reasons in the commit
  message.
- Name a value that a reader or a writer handles with a `let`, not with
  a comment, as in `let reserved = [0; 16];` and `.bytes(&reserved)`. A
  value that is read and not used is `let _reserved = r.take::<16>();`.
- Change a comment only with the code it describes.

## Logging

Use `tracing`. Use `error!` and `warn!` for problems. Use `debug!` for
routine events on one connection or transfer. Use `info!` for rare
server events, such as startup. A path that a client can repeat logs
at `debug!`.

## Checks

```sh
cargo +nightly fmt --all
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items
cargo test --workspace
cargo test -p hotline-server <test_name>
gitlint --commits main..HEAD
```

Session tests build their fixtures with `test_session` in
`crates/hotline-server/src/session/test_support.rs`, without a socket.

## Git

- Make small commits that each build and pass the tests. Before you
  split a change, show the planned commits to the user.
- Write the subject as `area: summary`. The summary is a short
  imperative sentence that starts with a lowercase letter. The area
  is the crate that the change is about, without `hotline-`, such as
  `proto`, `server`, `client`, or `daemon`. Add a module path when
  the change stays in one module, such as `server/session`. Use
  `htxf` for a file transfer change that is about more than one
  crate, `plan` for a change only to `plan.md`, `agents` for a change
  only to `AGENTS.md`, `gitlint` for `.gitlint`, and `workflows` for
  `.github/workflows/`. A `gitlint` rule checks the area against the
  changed files.
- Put the reasons in the body. Add `Fixes #N` when a commit closes an
  issue. Put issue references only in commit messages.
- Stage files by name. Keep the changes the user already staged.
- Put a `plan.md` update in the commit for its work.
- End with one `Co-Authored-By:` trailer for each model that worked on
  the change. Name the exact model, for example
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Start the next backlog item only when the user says so.
