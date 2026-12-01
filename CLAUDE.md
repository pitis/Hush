# Hush

Signal client for macOS, Windows and Linux: a Rust core (`core/sig-core`) on
[presage](https://github.com/whisperfish/presage) + a Rust app on GPUI (`core/desktop`).
Unofficial, for anyone on those systems: each merge is followed by a public release
(`make publish`). AGPL-3.0 (inherited from presage).

- Spec: `docs/superpowers/specs/2026-10-15-m1-daily-driver-design.md`
- Plans: `docs/superpowers/plans/`
- Board: <https://github.com/users/pitis/projects/2> (issues in `pitis/hush`)

## Working principles

1. **Don't assume. Don't hide confusion. Surface tradeoffs.**
2. **Minimum code that solves the problem. Nothing speculative.**
3. **Touch only what you must. Clean up only your own mess.**
4. **Define success criteria. Loop until verified.**

## Ticket flow

An issue linked or named in chat **is the instruction to run this whole flow, end to end,
without asking whether to start.** Stop and ask only for product decisions the issue does not
answer, never for mechanics.

1. Read the issue fully, and its task in the plan if it points to one. Check for an existing PR
   and branch (`gh pr list --state all`, `git branch -a`).
2. Work in **a worktree**, never by switching branches in the main checkout (other sessions
   share it). New work: `make worktree name=<slug> branch=<type>/<slug>` (`feat/`, `fix/`,
   `chore/`, `perf/`; named right from the start — a PR's branch cannot be renamed); add
   `base=origin/<branch>` to stack on an open PR. An existing branch: its worktree, then
   **`make update` before writing code**. `make card issue=<n> status="In progress"`.
3. Implement test-first. A test proves a fix only if it failed before the fix.
4. Verify: `make format && make check`. UI changes: run the app (`make run`) and look; its
   snapshots render the demo screens to PNGs in an absolute `<dir>`:
   `cd core && cargo run -p hush-desktop --features snapshot -- --snapshot <dir>`.
5. Keep the spec/plan current on this branch when the change contradicts them.
6. Push and open the PR with `gh pr create`. Title: the effect in a plain sentence. Body: what
   changed, why, how it was tested, `Closes #<n>`. `make card issue=<n> status="In review"`.
7. **Right after opening the PR, without being asked,** run `/pr-review-toolkit:review-pr` on
   the PR's own diff (`git diff origin/main...HEAD`; a stacked PR's base is its parent branch).
   There are no other reviewers, so this is the review. Fix every Critical and Important
   finding on the same branch without waiting, re-run the checks, push, and post one PR comment
   listing each finding and its fix; declining a finding is a stated ruling, not silence. A
   finding that needs a product decision stays unfixed and goes to the owner. Then report the
   same in chat. The PR is ready for the owner only after this step.
8. **Merge only on the owner's go**: squash (`gh pr merge --squash --delete-branch`), then
   `make card issue=<n> status="Done"`, then `make publish`: it releases the merged main as the
   next version with the macOS app, and the release workflow adds Windows and Linux.

## Worktrees

- `make worktree` creates `worktrees/<PR number>--<slug>` (the number is a guess until the PR
  exists): a new branch starts from the latest `origin/main` (or `base=origin/<branch>`); an
  existing branch is checked out as is. Build output lives per worktree (`core/target`), so the
  first build in a new worktree is slow.
- `make update` merges `origin/main`, or the stacked base until its PR is merged, into the
  branch; on a conflict it makes no merge and prints the `git merge` to run.
- Remove a worktree with `git worktree remove` once its PR is merged or closed (check
  `git status` there first). `worktrees/publish` stays so `make publish` builds incrementally
  (its release build takes disk like any worktree's); removing it is safe (the next publish
  recreates it, slowly). Don't edit there: `make publish` refuses local changes.

## Git

- **Never `--no-verify`.** The hooks in `.githooks/` (enabled by `make setup`) and `make check`
  are the only gate; there is no CI (the one workflow builds releases). Fix the cause or stop and
  ask.
- **Never force-push, never rebase a pushed branch.** To catch up: `make update`. Same for
  `commit --amend` or `reset --hard` on pushed commits.
- One issue = one PR; review fixes go on the same branch. No `#NNN` in commit messages (only in
  PR bodies).
- No AI attribution anywhere (no `Co-Authored-By`, no "Generated with").
- Screenshots and test evidence stay out of the repo.

## Stack rules

- presage is pinned to one git rev in `core/sig-core/Cargo.toml`; bump it only in its own PR.
  Keep the `[patch.crates-io] libsqlite3-sys` entry in `core/Cargo.toml` in sync with presage's,
  and the non-Apple `libsqlite3-sys` version in `core/sig-core/Cargo.toml` with that entry. For
  now the entry is whisperfish/rusqlite#2 (presage's rev plus two fixes: arm64 Linux, and no
  SQLCipher teardown at exit): whisperfish's merged commit once that PR merges, and in sync with
  presage again once presage's entry has both fixes (its rev today would break the arm64 build).
- No `cdsi` feature (BoringSSL/OpenSSL conflict with SQLCipher).
- Off Apple platforms SQLCipher must use the fork's Rust crypto (`bundled-sqlcipher-custom-crypto`,
  `core/sig-core/Cargo.toml`), never OpenSSL: RingRTC's prebuilt WebRTC carries BoringSSL, whose
  OpenSSL-named functions take SQLCipher's calls (a crash on the first write). Apple keeps CommonCrypto.
- presage's `Manager`/store are `!Send`: call them only from one dedicated thread (the core's actor, Task 5).
- Never log message content; ids and errors only.
- On macOS the app ships as `Hush.app` (`make bundle`, `scripts/bundle.sh`), signed with the
  owner's Apple Development identity (team `95KQ82C586`) when it is in the keychain: the keychain
  then trusts every rebuild with the key. Else ad-hoc, which it trusts for one build only (a prompt
  per build). Its bundle id is the removed Mac app's, `dev.pitis.hush`: `make install` replaces that
  app's /Applications/Hush.app, and macOS's notification permission for it carries over.
- No "Signal" name or logo in the app.
- Releases (`make publish`, `scripts/publish.sh`): v0.1, then 0.1.1, 0.1.2, …; `version=0.2` starts
  a line; an already released commit is skipped. It builds origin/main's `Hush.app` (arm64) in
  `worktrees/publish` with the release's version (`HUSH_VERSION`, shown in About) and makes the
  GitHub release; `.github/workflows/release.yml` then builds Windows x64 and Linux x64 and arm64
  (on Ubuntu 24.04: glibc 2.39 and later), checks each starts, and attaches them. A failed one
  re-runs with `gh workflow run release.yml -f tag=v<version>`. Releases are public.
- The desktop app (`core/desktop`) uses GPUI through `gpui-kit`, which follows the latest stable
  Rust: the toolchain is pinned in `core/rust-toolchain.toml`; bump it with gpui-kit. Its data
  folder ("Hush") and key (`dev.pitis.hush`/`db-key`) are the same on every system, and on macOS
  the former Swift app's own, opened as they are: renaming either orphans the data
  (`core/desktop/src/app/home.rs`, `core/desktop/src/key.rs`).
- `HUSH_DATA_DIR` points the app at another folder, its key in a file there (`dev-key`), never
  the keychain: for development and testing only, the key sits next to the data. Agents and
  scripts that launch the app set it to a throwaway folder: never run the app against the owner's
  data. `make perf` is the exception: it measures the owner's linked data, and only the owner runs
  it.

## Commands

`make setup` · `make desktop` · `make run` · `make bundle` · `make install` · `make publish` ·
`make perf` · `make format` · `make lint` ·
`make test` · `make check` ·
`make worktree name=… branch=…` · `make update` · `make card issue=… status=…`
