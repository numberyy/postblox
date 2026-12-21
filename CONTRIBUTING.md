# Contributing to postblox

Thanks for your interest! postblox is small and pre-1.0 — clarity beats
ceremony. A few hard rules.

Open PRs against `main`. Use topic branches: `feat/<name>`, `fix/<name>`,
`docs/<name>`, `chore/<name>`.

## Before opening a PR

```sh
just check              # format, lints, tests
just test-mail-server   # tests with Dovecot; needs podman or docker
just demo               # the mail program with invented mail
just bench              # times of the common requests
```

CI runs the same across Linux + macOS plus an MSRV build. PRs must be green
before review.

## Commit style

[Conventional Commits](https://www.conventionalcommits.org/), imperative
mood, one logical change per commit.

```
feat: add inbox sync worker
fix: correct thread assignment for In-Reply-To headers
test: cover MIME boundary edge cases
docs: explain the rules for agents
chore: update sqlx
```

## Code style

These are hard rules, not suggestions — a violation is a PR comment.

1. **Every PR must be usable by itself.** No trait setup for "the next
   PR," no placeholder files, no empty modules with `todo!()`.
2. **No abstractions before the third use.** Write concrete first; extract
   a trait only when three real implementations create duplication.
   (Grouping arguments into a record/options struct is data, not an
   abstraction — that's fine.)
3. **Delete code that isn't tested.** Untested, unreachable code is a
   liability. No test and no live path → remove it.
4. **Bound everything.** No unbounded channels, queues, or pools. Every
   buffer has a cap.
5. **Comments explain WHY, not WHAT.** If you need a comment to say what
   the code does, simplify the code instead.
6. **`thiserror` per module — no giant `AppError`.** `anyhow` is confined
   to `src/bin/`, `examples/` and `benches/`. Error messages are lowercase with no
   trailing punctuation.
7. **Never `let _ = <Result>`** without a `// best-effort …` comment
   explaining why the error is dropped.
8. **No mutable global state** — no `lazy_static!`, no mutable statics.
   Immutable `OnceLock` handle caches (e.g. a shared HTTP client) are fine.
9. **Async is for real I/O only** (HTTP, DB, sockets, subprocesses).
   Parsing, formatting, theme resolution, and small state transitions stay
   sync.

### Layering

- `crates/postblox-mail/` MUST NOT import any framework crate — no tokio,
  sqlx, reqwest, ratatui, lettre, or anyhow. It owns the parser, the builder,
  replies, and the cleaning of text and HTML as framework-free code.
- Only the daemon opens the database, the keyring and connections to mail
  servers. The mail program, the command line and the MCP server send it an
  `Op` (`src/ops.rs`) over the socket.
- The daemon decides what an agent may do (`src/daemon/policy.rs`). A client is
  never the only place of a check.
- A tool for agents is one entry in `src/tools.rs`. The MCP server and the
  command line both come from it.

### Naming

- `PascalCase` types/traits, `snake_case` fns/modules,
  `SCREAMING_SNAKE_CASE` consts. Acronyms as words: `Uuid`, `Mcp`, `Http`.
- 4-space indent, `max_width = 100`, edition 2021. Run `cargo fmt` on save.

## Tests

- New module → tests for that module. No exceptions.
- Database tests use an in-memory pool: `db::test_pool()`. Tests of sync and of
  the daemon use a mail server in memory: `imap::fake::FakeServer`.
- `tests/program.rs` starts the real program. `tests/mail_server/` starts it
  with a real IMAP server. Both use `tests/support/`, which gives each test its
  own directory and puts a deadline on each wait.
- Edge cases (empty/zero, one, many, boundary, malformed, unicode,
  concurrent) are mandatory, not optional.
- Test naming: `test_<thing>_<scenario>_<expected_result>`.
- Mock at trait boundaries, not at depth. Tag external/slow tests with
  `#[ignore]` plus a one-line reason.

## Releases

1. Open a PR that sets the new version in `Cargo.toml`: `version` in
   `[workspace.package]` and the `postblox-mail` requirement. In
   `CHANGELOG.md`, change `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD`, add a
   new empty `## [Unreleased]` above it, and update the links at the end.
2. After the merge, tag the merge commit on `main` with a signed tag and push
   the tag:

   ```sh
   git tag -s vX.Y.Z -m "postblox X.Y.Z"
   git push origin vX.Y.Z
   ```

3. The `Release` workflow checks the tag, builds the program for Linux and
   macOS, and then waits. Approve it in the `release` environment. It makes
   the GitHub release with the files and their attestation, and publishes
   `postblox-mail` and `postblox` on crates.io.

A version on crates.io stays forever; you can only yank it.

## Licensing your contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in postblox by you, as defined in the Apache-2.0
license, shall be dual-licensed as MIT OR Apache-2.0, without any
additional terms or conditions.

## Reporting bugs / asking questions

- **Bug reports**: open a GitHub issue with the bug template.
- **Security issues**: see [`SECURITY.md`](SECURITY.md). Don't open a
  public issue.
- **Feature requests**: open an issue with the feature template; small,
  surgical, justified.

Be respectful and assume good faith. That's the whole code of conduct.
