# nats-hub developer entrypoints. See CONTRIBUTING.md.
# All targets auto-apply the build env from scripts/dev/lib.sh
# (repo-local nats-server on PATH, BINDGEN fix when needed).

SHELL := /usr/bin/env bash
DEV   := scripts/dev
ENV   := source $(DEV)/lib.sh &&
PY    := .venv/bin/python

.PHONY: help doctor setup setup-extras build build-release test test-rust test-py test-bound test-durable test-umask test-remote-mcp demo-remote-mcp test-acs check-no-storage check-windows lint fmt up clean-run clean prune

help: ## Show targets
	@grep -E '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN{FS=":.*?## "}{printf "  \033[36m%-14s\033[0m %s\n", $$1, $$2}'

doctor: ## Check toolchain; prints a fix for anything missing
	@$(DEV)/doctor.sh

setup: ## Install nats-server (.tools/bin) + Python venv (.venv). Idempotent.
	@$(DEV)/setup.sh

setup-extras: ## setup + optional SDKs (ACP, Cursor, Telegram, Discord)
	@$(DEV)/setup.sh --extras

build: ## cargo build (all bins, incl. hub-tui)
	@$(ENV) cargo build --workspace --bins --features tui

build-release: ## cargo build --release
	@$(ENV) cargo build --workspace --release --bins --features tui

test: test-rust test-py ## Run all tests (Rust against a throwaway NATS + hub-server, then Python)

test-rust: ## Rust tests against an isolated nats-server + hub-server (random port)
	@$(DEV)/with_stack.sh cargo test --workspace --features tui

test-bound: ## Full suite with --require-bound-identity (identity-bound subjects only)
	@NATS_HUB_REQUIRE_BOUND=1 $(MAKE) --no-print-directory test

test-durable: ## Full suite with hub-server --durable (JetStream delivery; docs/DELIVERY.md)
	@NATS_HUB_DURABLE=1 $(MAKE) --no-print-directory test

test-umask: ## Python suite and the acs crate under umask 077 (nothing may rely on the default 022)
	@umask 077 && $(MAKE) --no-print-directory test-py
	@umask 077 && $(ENV) cargo test -p acs

test-remote-mcp: ## Remote MCP endpoint e2e on an operator-mode stack (docs/REMOTE_MCP.md)
	@scripts/dev/operator_stack.sh $(PY) -m pytest -q -s tests/python/test_remote_mcp_e2e.py

demo-remote-mcp: ## Run the remote MCP endpoint + dev stub control plane (scripts/dev/remote_mcp_demo.sh --help)
	@scripts/dev/remote_mcp_demo.sh

test-acs: ## acs connector e2e on an operator-mode stack (docs/ACS_CONNECTOR.md)
	@scripts/dev/operator_stack.sh $(PY) -m pytest -q -s tests/python/test_acs_e2e.py

test-py: ## Python tests (pytest) against an isolated nats-server + hub-server
	@$(DEV)/with_stack.sh $(PY) -m pytest -q tests/python

check-no-storage: ## Apache client (all targets) and server library without persistence
	@$(DEV)/check_no_storage.sh

check-windows: ## Cross-check acs and the client crate for Windows (needs the x86_64-pc-windows-gnu target and mingw-w64)
	@$(ENV) cargo clippy --target x86_64-pc-windows-gnu -p acs -p nats-hub-client --all-targets --features nats-hub-client/tui -- -D warnings

lint: ## fmt check + clippy
	@$(ENV) cargo fmt --all -- --check && cargo clippy --workspace --all-targets --features tui

fmt: ## cargo fmt
	@cargo fmt --all

up: ## Local stack: nats-server + hub-server + visualizer + 2 echo workers (Ctrl+C stops)
	@$(DEV)/up.sh

clean-run: ## Delete local dev-stack state (.tools/run: DB, JetStream, logs)
	rm -rf .tools/run

clean: ## cargo clean for THIS checkout's target dir
	@$(ENV) cargo clean

prune: ## Remove merged git worktrees (+ their target dirs) and GC the shared build cache
	@$(DEV)/prune.sh


.PHONY: test-manifest
test-manifest: ## Test manifest writer and accept policy with bound and durable delivery
	NATS_HUB_MANIFEST=1 NATS_HUB_REQUIRE_BOUND=1 scripts/dev/with_stack.sh cargo test --test manifest_ops --test provenance_live --test identity_hub_admin --test accept_policy
	NATS_HUB_MANIFEST=1 NATS_HUB_REQUIRE_BOUND=1 scripts/dev/with_stack.sh .venv/bin/python -m pytest -q tests/python/test_accept_policy.py
	NATS_HUB_MANIFEST=1 NATS_HUB_REQUIRE_BOUND=1 NATS_HUB_DURABLE=1 scripts/dev/with_stack.sh cargo test --test manifest_ops --test provenance_live --test identity_hub_admin --test accept_policy
	NATS_HUB_MANIFEST=1 NATS_HUB_REQUIRE_BOUND=1 NATS_HUB_DURABLE=1 scripts/dev/with_stack.sh .venv/bin/python -m pytest -q tests/python/test_accept_policy.py
