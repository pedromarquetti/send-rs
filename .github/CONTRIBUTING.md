# Contributing to send-rs

<!--toc:start-->

- [Contributing to send-rs](#contributing-to-send-rs)
  - [1. Before You Start](#1-before-you-start)
  - [2. Code of Conduct on Using AI](#2-code-of-conduct-on-using-ai)
  - [3. Contribution Workflow](#3-contribution-workflow)
    - [Small Changes (Typos, Minor Bugfixes, Small Cleanups)](#small-changes-typos-minor-bugfixes-small-cleanups)
    - [Big Changes (New Features, Architectural Changes, Refactors)](#big-changes-new-features-architectural-changes-refactors)
  - [4. Rust Quality & Testing Standards](#4-rust-quality-testing-standards)
  - [5. Commit Message Conventions](#5-commit-message-conventions)
  - [6. Release Process (Maintainers)](#6-release-process-maintainers)

<!--toc:end-->

First off, thank you for considering contributing to `send-rs`! Contributions
from the community help make this project better for everyone.

Below is a set of guidelines and best practices to follow when contributing to
this project.

## 1. Before You Start

To avoid duplicate work or conflicting updates, please complete the following
steps before writing any code:

1. **Check for Open Issues:**\
   Browse the
   [GitHub Issue Tracker](https://github.com/pedromarquetti/send-rs/issues) to
   see if someone else has already reported the issue or requested the feature.

2. **Search Codebase Tags:**\
   Check the codebase itself for pre-existing annotations. Maintainers and
   previous contributors often leave comments like `TODO`, `BUG`, or `INFO`
   directly in the source files.\
   _Tip:_ You can search for these tags locally using `grep`:
   ```bash
   grep -rnw 'src/' -e 'TODO' -e 'BUG' -e 'INFO'
   ```

---

## 2. Code of Conduct on Using AI

This project is built with the help of AI tooling, and we welcome AI-assisted
contributions, however, using AI requires extra attention to code quality:

- **Re-read and Verify Everything:** Always double- or triple-check any
  AI-generated code before committing. You are fully responsible for the
  functionality, safety, and logic of the code you submit.
- **Eliminate Redundancies:** AI tools often generate unnecessary boilerplate,
  redundant helper functions, or duplicated logic. Keep code clean, lean, and
  idiomatic.
- **Respect File Scope:** **Do not touch files outside the specific issue you
  are working on.** AI assistants often attempt broad refactors or format files
  in adjacent directories. Keep your diff strictly limited to the problem at
  hand.

---

## 3. Contribution Workflow

### Small Changes (Typos, Minor Bugfixes, Small Cleanups)

For minor updates, you can jump straight to creating a Pull Request:

1. **Fork** the repository to your own GitHub account.
2. **Clone** your fork locally:
   ```bash
   git clone https://github.com/YOUR_USERNAME/send-rs.git
   cd send-rs
   ```
3. Create a descriptive feature branch:
   ```bash
   git checkout -b fix/brief-description
   ```
4. Make your changes in your local environment.
5. Push your branch to GitHub and **create a Pull Request (PR)** against the
   `master` branch.

### Big Changes (New Features, Architectural Changes, Refactors)

1. **Create an Issue First:** Before writing code for major changes,
   [open a new issue](https://github.com/pedromarquetti/send-rs/issues/new)
   detailing what you plan to change and why.
2. **Discuss:** Wait for feedback and maintainer approval. Discussing design
   decisions early saves time for everyone.
3. **Follow the Workflow:** Once agreed upon, follow the standard Fork > Branch
   > Code > PR workflow described above.
4. **Reference the Issue:** Link your PR to the issue by including
   `Closes #<issue-number>` in the PR description.

> [!NOTE]
> Big changes without a discussion first will be rejected

---

## 4. Rust Quality & Testing Standards

To keep `send-rs` robust and maintainable, all PRs must adhere to standard Rust
tooling and checks:

**Build prerequisites:** Linux needs `libasound2-dev`, `libsqlite3-dev`, and
`pkg-config`; macOS needs Xcode Command Line Tools (plus system SQLite and
`pkg-config` if `libsqlite3-sys` cannot find it); Windows needs vcpkg with
`sqlite3:x64-windows-static` and `VCPKGRS_TRIPLET=x64-windows-static`. Video
playback uses `ffmpeg` and `ffprobe` on `PATH`. Do not enable `whatsapp-rust`'s
`sqlite-storage-bundled` feature — it collides with `grammers-session`'s SQLite
at link time.

1. **Format Code:**\
   Ensure your code matches the project styling by running:
   ```bash
   cargo fmt --all
   cargo fmt --all -- --check
   ```
2. **Run Linter:**\
   Check for warnings or bad practices using Clippy (the CI command):
   ```bash
   cargo clippy --locked --all-targets --all-features -- -D warnings
   ```
3. **Pass Tests:**\
   Ensure existing tests pass and add new unit/integration tests for your
   changes where appropriate:
   ```bash
   cargo test --locked --all-targets
   ```
4. **Verify the package:**\
   Run from a clean tree; this builds the crate exactly as crates.io receives
   it (CI runs the same check):
   ```bash
   cargo publish --dry-run --locked
   ```

---

## 5. Commit Message Conventions

Clear commit messages help maintainers review changes quickly:

- Use the imperative mood (e.g., `add feature` instead of `added feature`).
- Keep the first line short (under 72 characters).
- Prefix commits logically where possible:
  - `feat:` for new features
  - `fix:` for bug fixes
  - `docs:` for documentation updates
  - `refactor:` for code restructuring without behavior changes
  - `test:` for adding or updating tests
  - `ci:` for CI, release, and workflow changes

---

## 6. Release Process (Maintainers)

1. Update `[package] version` in `Cargo.toml` and run `cargo check --locked` so
   the root `send-rs` entry in `Cargo.lock` follows. Update README/install
   documentation if build prerequisites changed.
2. Run the full check suite in section 4 on a clean tree, including
   `cargo publish --dry-run --locked`.
3. Commit, create the matching tag (`vX.Y.Z`), and push the tag. The pre-push
   hook rejects a tag whose version does not match `Cargo.toml`.
4. Pushing the tag runs `.github/workflows/release.yml`: CI and package
   verification, multi-OS release builds, `publish-crate` (crates.io via OIDC in
   the `release` environment), and GitHub release creation. If the version is
   already on crates.io, the upload steps skip and the release still completes.
5. Never move or delete a released tag; publish a new version instead. Do not
   rename `release.yml` or the `release` environment without updating crates.io
   Trusted Publishing.

---

Thank you again for helping improve **send-rs**!
