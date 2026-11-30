.DEFAULT_GOAL := help
SHELL := /bin/bash -o pipefail

.PHONY: help setup desktop run bundle install publish perf test check format lint worktree update card

help: ## List available commands
	@grep -E '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-10s\033[0m %s\n", $$1, $$2}'

setup: ## One-time on macOS: protobuf, git hooks
	brew install protobuf
	git config core.hooksPath .githooks

## ── Build ────────────────────────────────────────────────────────────

desktop: ## Build the app (GPUI: Windows, Linux, macOS) into core/target/debug/hush
	cd core && cargo build -p hush-desktop

run: ## Build and launch the app
	cd core && cargo run -p hush-desktop

bundle: ## macOS: build the release app into a signed core/target/bundle.noindex/Hush.app
	scripts/bundle.sh

install: ## macOS: build Hush.app and put it in /Applications, in place of the one there
	scripts/bundle.sh --install

publish: ## macOS: release origin/main as the next version on GitHub: make publish [version=0.2]
	scripts/publish.sh $(version)

perf: ## Build the release app and measure it against the M1 budget: size, launch, idle RAM and CPU (macOS, linked)
	cd core && cargo build -p hush-desktop --release
	scripts/perf.sh core/target/release/hush

## ── Gate ─────────────────────────────────────────────────────────────

format: ## Format the Rust sources
	cd core && cargo fmt

lint: ## rustfmt check, clippy -D warnings
	cd core && cargo fmt --check
	cd core && cargo clippy --all-targets -q -- -D warnings
	@# the app's window tests build only with this feature
	cd core && cargo clippy --all-targets --features hush-desktop/snapshot -q -- -D warnings
	@# the app as it ships: the two above build the core with its tests' `test-exit` feature
	cd core && cargo clippy -p hush-desktop -q -- -D warnings

test: ## The Rust tests, the app's window tests too
	@# the window tests build only with this feature (workspace-wide, so the core's dependencies
	@# keep the features of the plain build and aren't compiled twice)
	cd core && cargo test --features hush-desktop/snapshot -q

check: lint test ## The full gate: run before every push

## ── Workflow ─────────────────────────────────────────────────────────

worktree: ## New worktree: make worktree name=<slug> branch=<type/slug> [base=origin/<stacked-on>]
	@test -n "$(name)" -a -n "$(branch)" || { echo "usage: make worktree name=<slug> branch=<type/slug> [base=origin/<branch>]"; exit 2; }
	scripts/worktree.sh "$(name)" "$(branch)" $(base)

update: ## In a worktree: merge origin/main (or the stacked base) into this branch
	scripts/update.sh

card: ## Move a board card: make card issue=<n> status="In progress"
	@test -n "$(issue)" -a -n "$(status)" || { echo 'usage: make card issue=<n> status="Todo|In progress|In review|Done|Needs decision"'; exit 2; }
	scripts/card.sh "$(issue)" "$(status)"
