# REST:ACT — consolidated developer commands.
#
# Wraps the canonical cargo invocations, the scripts/ black-box suites, the
# OpenAPI/supply-chain gates, and the Docker image build/run. `make` with no
# target prints the grouped help below.
#
# The host binds 127.0.0.1:8080 and only one instance runs at a time — use
# `make kill` before restarting (port-scoped; the black-box suites take
# RESTACT_TEST_PORT=<free port>, e.g. where a k3d load balancer owns :8080). Guest verbs + the JS/Python runners are built
# with cargo-component (separate from the workspace); `make build-all` does the
# lot, after which `make run` has the demo / docs / JS / Python tiers available.

# PORT is the docker publish address; PORT=0.0.0.0:8080 exposes the container on every interface.
# ---- Overridable variables (e.g. `make docker-run PORT=127.0.0.1:9090 TAG=v0.1.0`) -----
IMAGE      ?= ghcr.io/restact/restactd
TAG        ?= dev
PORT       ?= 127.0.0.1:8080
DATA_VOL   ?= restact-data
CONTAINER  ?= restact
JS_MANIFEST := examples/js-runner/Cargo.toml
PY_MANIFEST := examples/py-runner/Cargo.toml
WR_MANIFEST := examples/wasm-runner/Cargo.toml
WR_HARNESS_MANIFEST := examples/wasm-runner/harness/Cargo.toml
SDK_MANIFEST := sdk/rust/Cargo.toml
# The `restact mcp` bridge's black-box milestone suites (cli/scripts/mcp/m<N>-*.sh, one per
# landed milestone).
MCP_SUITES := m0-core m4-transport m7-data-blobs m9-admin-reg m10-auth-delegation m14-http-verbs

.DEFAULT_GOAL := help
SHELL := /usr/bin/env bash

##@ Setup
.PHONY: bootstrap
bootstrap: ## Idempotent dev setup: Rust toolchain + wasm32-wasip2, cargo-component and wasm-tools at their pins, and the gate tools (gitleaks, cargo-deny, cargo-nextest, shellcheck, node, actionlint, zizmor, PyYAML, jsonschema)
	./scripts/bootstrap.sh

##@ Build
.PHONY: build
build: ## Build the host binary and the restact client (debug), one package at a time so `make run` reuses the host build
	cargo build -p restactd
	cargo build -p restact

.PHONY: build-release
build-release: ## Build the host binary (release)
	cargo build -p restactd --release

.PHONY: build-examples
build-examples: ## Build the Rust example verbs (render-html/pdf, obj-probe, word-count, summarize, netizen)
	./scripts/build-examples.sh

.PHONY: build-js-runner
build-js-runner: ## Build the trusted QuickJS runner (text/javascript tier, ADR-0024)
	./scripts/build-js-runner.sh

.PHONY: js-gap-figures
js-gap-figures: build-js-runner ## Measure the largest fuel between two clock reads per class on the built JS runner and rewrite the table in examples/js-runner/README.md
	RESTACT_REQUIRE_JS=1 RESTACT_JS_GAP_README=$(CURDIR)/examples/js-runner/README.md cargo test -p restactd --test js_runner_gap_figures -- --ignored gap_figures

.PHONY: js-url-search
js-url-search: build-js-runner ## Search for the dearest URL input (mixes of character classes at the limit, in every place a URL holds text) and print the ten largest stretches between clock reads
	RESTACT_REQUIRE_JS=1 cargo test -p restactd --test js_runner_gap_figures -- --ignored --nocapture url_input_search

.PHONY: build-py-runner
build-py-runner: ## Build the trusted monty runner (text/x-python tier, ADR-0025)
	./scripts/build-py-runner.sh

.PHONY: build-wasm-runner
build-wasm-runner: ## Build the wasm-runner pair (compiler + runtime components, ADR-0162) into examples/wasm-runner/target/wasm-runner/
	./scripts/build-wasm-runner.sh

.PHONY: test-wasm-runner
test-wasm-runner: build-wasm-runner ## wasm-runner: native unit tests under both feature sets, then the harness against the built pair
	EXAMPLES="demo word-count netizen http-probe" ./scripts/build-examples.sh
	cargo test --locked --manifest-path $(WR_MANIFEST)
	cargo test --locked --manifest-path $(WR_MANIFEST) --no-default-features
	cargo test --locked --manifest-path $(WR_HARNESS_MANIFEST)
	node --test examples/wasm-runner/calibration/inputs.test.mjs examples/wasm-runner/calibration/trapped.test.mjs examples/wasm-runner/calibration/assemble.test.mjs examples/wasm-runner/calibration/node/envelope.test.mjs

.PHONY: clippy-wasm-runner
clippy-wasm-runner: ## Clippy (warnings are errors) on the wasm-runner, native and wasm32-wasip2, both feature sets
	cargo clippy --locked --manifest-path $(WR_MANIFEST) --all-targets -- -D warnings
	cargo clippy --locked --manifest-path $(WR_MANIFEST) --all-targets --no-default-features -- -D warnings
	cargo clippy --locked --manifest-path $(WR_MANIFEST) --lib --target wasm32-wasip2 -- -D warnings
	cargo clippy --locked --manifest-path $(WR_MANIFEST) --lib --target wasm32-wasip2 --no-default-features -- -D warnings
	cargo clippy --locked --manifest-path $(WR_HARNESS_MANIFEST) --all-targets -- -D warnings

.PHONY: build-runners
build-runners: build-js-runner build-py-runner ## Build both scripting-tier runners

.PHONY: build-all
build-all: build build-examples build-runners ## Build host + example verbs + both runners

##@ Run
.PHONY: run
run: ## Run the host (debug) on :8080 with the example content (RESTACT_SEED_DIRS) and the playground's origin admitted (make playground serves it) — build-all first for the demo/docs/JS/Python tiers
	RESTACT_SEED_DIRS=examples:docs RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160 cargo run -p restactd

.PHONY: run-release
run-release: ## Run the host (release) on :8080 with the example content (RESTACT_SEED_DIRS) and the playground's origin admitted
	RESTACT_SEED_DIRS=examples:docs RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160 cargo run -p restactd --release

# Outside the suites' ports (9171-9174, 9180-9184, 9190-9194, 9201-9204); 9190 is C4_LOCAL_PORT.
PLAYGROUND_PORT ?= 9160

.PHONY: playground
playground: ## Serve examples/playground/ (a static page, no build) on 127.0.0.1:$(PLAYGROUND_PORT) (default 9160); it calls the host that make run starts
	python3 -m http.server $(PLAYGROUND_PORT) --bind 127.0.0.1 --directory examples/playground

.PHONY: kill
kill: ## Stop the restactd on RESTACT_BIND's port (default 8080); an isolating host lsof cannot see is found through RESTACT_DATA_DIR's lock. Leaves other processes alone
	@p="$${RESTACT_BIND##*:}"; p="$${p:-$${RESTACT_TEST_PORT:-8080}}"; . scripts/lib/test-host.sh; test_host_kill_port "$$p"; test_host_kill_locked "$$p"

##@ Test / lint / CI gates
.PHONY: test
test: ## Unit tests (workspace)
	cargo test --workspace

.PHONY: test-members
test-members: ## Unit tests for the workspace members other than restactd (CI's lint-test); restactd's own suite is `make host-tests`
	cargo test --workspace --exclude restactd

.PHONY: host-tests
host-tests: build-runners build-examples ## restactd's whole suite once, every artifact required (CI's suites-host job; ~7 min warm, scripts/ci/host-tests.sh)
	scripts/ci/host-tests.sh

.PHONY: test-runners
test-runners: ## Unit tests for the workspace-excluded JS + Python runners
	cargo test --manifest-path $(JS_MANIFEST)
	cargo test --manifest-path $(PY_MANIFEST)

.PHONY: coverage
coverage: ## UNIT line coverage (host crate, default features). Excludes the PostgreSQL backend (not compiled) — it is non-unit-testable; see coverage-functional
	cargo build -p restactd  # the standalone bin the process-isolation worker tests spawn
	cargo llvm-cov --package restactd --bin restactd --summary-only

.PHONY: coverage-functional
coverage-functional: ## FUNCTIONAL (black-box) line coverage — instruments the host + runs postgres-test + spike-smoke; the ONLY coverage of pg/*.rs + the cross-node wiring
	./scripts/coverage-functional.sh

.PHONY: clippy
clippy: ## Clippy across the workspace (warnings are errors); with fmt-check, one of the two style gates
	cargo clippy --workspace --all-targets -- -D warnings

# One run for the three features: a release is built with none of them or all of them.
.PHONY: clippy-features
clippy-features: ## Clippy on the host with the `openbao`, `otel` and `postgres` features on together (warnings are errors)
	cargo clippy -p restactd --features openbao,otel,postgres --all-targets -- -D warnings

.PHONY: clippy-guests
clippy-guests: ## Clippy (native, warnings are errors) on the workspace-excluded restact-sdk (object,json) and both runner TCBs, + the SDK unit tests
	cargo clippy --manifest-path $(SDK_MANIFEST) --features object,json --all-targets -- -D warnings
	cargo test --manifest-path $(SDK_MANIFEST) --features object,json
	cargo clippy --manifest-path $(JS_MANIFEST) --all-targets -- -D warnings
	cargo clippy --manifest-path $(PY_MANIFEST) --all-targets -- -D warnings

# ADR-0100 C.7a: the `otel` feature (OTLP export) has its own test surface,
# which the default `test` above never compiles. `test-otel`'s
# process-level pins spawn the host against an in-repo stub collector and
# deploy JS verbs, so it wants the JS runner (`make build-js-runner`) and
# RESTACT_REQUIRE_JS=1 to make a missing runner a failure, not a skip.
.PHONY: test-otel
test-otel: ## Host tests with the ADR-0100 `otel` feature on (build the JS runner first; set RESTACT_REQUIRE_JS=1)
	cargo test -p restactd --features otel

.PHONY: ci-otel
ci-otel: clippy-features build-js-runner ## The `otel` legs as CI's `otel` job runs them: JS runner built, only the lib tests the otel and openbao features add and their integration binaries (scripts/ci/otel-tests.sh)
	scripts/ci/otel-tests.sh

.PHONY: openapi-validate
openapi-validate: ## Validate the x-restact OpenAPI schema + examples (needs PyYAML + jsonschema: install commands in the header of scripts/ci/requirements.txt)
	python3 openapi/scripts/validate.py

.PHONY: js-test
js-test: ## Playground JS unit tests (esc() output-encoding / XSS regressions; needs node)
	node --test examples/playground/play.test.mjs

.PHONY: deny
deny: ## cargo-deny over the workspace + the three runner TCBs, the wasm-runner harness + the restact-sdk (advisories/licenses/bans/sources)
	cargo deny --locked check
	cargo deny --all-features check  # ADR-0100 D12 / C.7a pin 9: re-run with `otel` (and every other feature) on
	cargo deny --manifest-path $(JS_MANIFEST) --config deny.toml check
	cargo deny --manifest-path $(PY_MANIFEST) --target wasm32-wasip2 --config deny.toml check
	cargo deny --manifest-path $(PY_MANIFEST) --target x86_64-unknown-linux-gnu --config deny.toml check
	cargo deny --manifest-path $(SDK_MANIFEST) --config deny.toml check
	cargo deny --manifest-path $(WR_MANIFEST) --target wasm32-wasip2 --config deny.toml check
	cargo deny --manifest-path $(WR_HARNESS_MANIFEST) --config deny.toml check

# Third-party licence notices: one generated file per shipped artifact under release/notices (scripts/release/notices.sh).
NOTICE_TARGETS := x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin
# Only a TARGET given on the make command line counts: an exported TARGET (cross-compile setups set one) must not narrow the checks.
# Lazy: rustc runs only when a recipe expands TARGET, never for an unrelated target.
ifneq ($(origin TARGET),command line)
TARGET = $(shell rustc -vV | sed -n 's/^host: //p')
endif

.PHONY: notices check-notices notices-fingerprint-check notices-graph-check notices-verify
notices: ## Regenerate release/notices from the locked dependency graphs (needs cargo-about 0.9.3 and a registry); run it after a Cargo.lock, deny.toml or release-feature change
	./scripts/release/notices.sh --generate
check-notices: ## Guard (offline, no cargo): release/notices holds the expected files, matches notices.lock, and agrees with the release scripts, Cargo.lock and the toolchain pins
	./scripts/release/notices.sh --check
notices-fingerprint-check: ## The pull request gate: each graph's licence expressions and licence files still match release/notices/fingerprint.txt (cargo fetch + metadata, no cargo-about); TARGET=<triple> for one target
	@set -e; for t in $(if $(filter command line,$(origin TARGET)),$(TARGET),$(NOTICE_TARGETS)); do ./scripts/release/notices.sh --fingerprint-check --target "$$t"; done
notices-graph-check: ## Every crate the TARGET graphs build (default: this host's triple) is in the committed notices index (cargo tree only)
	./scripts/release/notices.sh --graph-check --target $(TARGET)
notices-verify: ## Regenerate the notices into a temp directory and byte-compare with release/notices (needs cargo-about 0.9.3)
	./scripts/release/notices.sh --verify

.PHONY: secrets-scan
secrets-scan: ## gitleaks over HEAD's whole history, as CI's supply-chain job runs it (the pre-commit hook scans only staged changes; config .gitleaks.toml)
	@gl="$$(mise which gitleaks 2>/dev/null || command -v gitleaks)" || { echo "secrets-scan: gitleaks not found -- run 'mise install' (pinned in mise.toml)"; exit 1; }; \
	"$$gl" git --redact --no-banner --verbose --log-opts=HEAD

.PHONY: check-toolchain-pin
check-toolchain-pin: ## Guard: mise.toml rust == rust-toolchain.toml channel, Cargo.toml rust-version == its major.minor
	./scripts/check-toolchain-pin.sh

.PHONY: check-version
check-version: ## Guard: the lockstep version is consistent across manifests, locks and changelogs; bump-version.sh's own tests run in release-static
	./scripts/release/bump-version.sh --check

.PHONY: check-unsafe
check-unsafe: ## Guard: two allow(unsafe_code) sites, counted by rustc, in host/cwasm; none in host/src (ADR-0119 D7)
	CHECK_UNSAFE_TARGET_DIR=$(CURDIR)/target ./scripts/check-unsafe.sh
	CHECK_UNSAFE_TARGET_DIR=$(CURDIR)/target ./scripts/check-unsafe-selftest.sh

.PHONY: check-verb-types
check-verb-types: ## Guard: sdk/bindings.json == wit/ == the JS/Python runners == sdk/js/restact.d.ts + sdk/python/*.pyi
	./scripts/check-verb-types-test.sh
	python3 -I scripts/check-verb-types.py

.PHONY: check-cargo-manifests
check-cargo-manifests: ## Guard: every Cargo.toml is a workspace member, excluded or its own workspace, no name collides (cargo install --git), and version floors hold
	./scripts/check-cargo-manifests-selftest.sh
	python3 scripts/check-cargo-manifests.py

.PHONY: check-bin-name
check-bin-name: ## Fail unless the host binary is named restactd
	@cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; m=json.load(sys.stdin); assert any(t["name"]=="restactd" and "bin" in t["kind"] for p in m["packages"] for t in p["targets"]), "restactd bin missing"'

.PHONY: check-old-name
check-old-name: ## Fail if a retired name (slash-form protocol name, old host crate, old repo slug, in-repo spec paths, old bridge name) reappears (scripts/check-old-name.sh, scripts/rebrand)
	./scripts/check-old-name.sh
	@env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE -u GIT_CONFIG_PARAMETERS -u GIT_CONFIG_COUNT GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null python3 scripts/rebrand/test_rebrand.py

.PHONY: check-old-name-selftest
check-old-name-selftest: ## Contract test for check-old-name: the retired restact-mcp binary name is refused in shell and JSON files, the names that stay are not
	./scripts/check-old-name-selftest.sh

.PHONY: check-make-help
check-make-help: ## Guard: `make help` says what each target does, with no issue references, plan task ids or CI runner names (self-tests first)
	./scripts/check-make-help.sh

.PHONY: check-internal-refs check-internal-refs-selftest
check-internal-refs: ## Fail if host/ cli/ conformance/ scripts/ sdk/ examples/ wit/ docs/ spec/decisions/ reference .superpowers/, review-*.md, downstream task ids, private downstream files, private repositories or the private downstream product
	./scripts/check-internal-refs.sh

check-internal-refs-selftest: ## Selftest of check-internal-refs: each rule fires on a planted fixture, the ADR-0022 name is exempt, a clean fixture passes
	./scripts/check-internal-refs-selftest.sh

.PHONY: check-mktemp check-mktemp-selftest check-tmp-leaks
check-mktemp: ## Fail on a bare mktemp in a tracked script, Makefile or workflow: give it a ${TMPDIR:-/tmp}/<name>.XXXXXX template
	./scripts/check-mktemp.sh

check-mktemp-selftest: ## Selftest of check-mktemp: each bare form fires; a template, -p, a comment and a prose mention do not
	./scripts/check-mktemp-selftest.sh

check-tmp-leaks: ## Run the tests that make temp dirs, each with an empty TMPDIR of its own, and fail if one leaves anything there
	./scripts/check-tmp-leaks.sh

.PHONY: check-loopback-publish check-loopback-publish-selftest
check-loopback-publish: ## Fail when a compose file or a container command in the docs publishes a host with no authentication beyond 127.0.0.1
	python3 -I scripts/check-loopback-publish.py

check-loopback-publish-selftest: ## Selftest of check-loopback-publish: each open publish fires; a loopback publish or one with authentication passes
	./scripts/check-loopback-publish-selftest.sh

.PHONY: fmt fmt-check
# The crates outside the Cargo workspace; the one list that fmt and fmt-check share. The wasm-runner pair's
# calibrated inputs stay unformatted until its next calibration (#1743); check-fmt-skips-pair guards that.
FMT_MANIFESTS = sdk/rust/Cargo.toml $(filter-out examples/wasm-runner/Cargo.toml,$(wildcard examples/*/Cargo.toml))

fmt: ## Format every Rust crate with rustfmt: the workspace, sdk/rust and every examples/* crate but the wasm-runner pair's inputs
	cargo fmt --all
	@for m in $(FMT_MANIFESTS); do cargo fmt --manifest-path "$$m" || exit 1; done

fmt-check: ## Fail if any Rust source is not rustfmt-formatted: the workspace, sdk/rust and every examples/* crate but the wasm-runner pair's inputs
	cargo fmt --all --check
	@for m in $(FMT_MANIFESTS); do cargo fmt --check --manifest-path "$$m" || exit 1; done

.PHONY: check-fmt-skips-pair check-fmt-skips-pair-selftest
check-fmt-skips-pair: ## Fail when make fmt would reformat a wasm-runner pair input, which would void its calibration
	FMT_MANIFESTS="$(FMT_MANIFESTS)" ./scripts/ci/check-fmt-skips-pair.sh

check-fmt-skips-pair-selftest: ## Self-test of check-fmt-skips-pair: a manifest list that includes the wasm-runner crate is refused
	FMT_MANIFESTS="$(FMT_MANIFESTS)" ./scripts/ci/test-fmt-skips-pair.sh

.PHONY: check-wallclock-elapsed check-wallclock-elapsed-selftest check-suite-run-dirs check-suite-run-dirs-selftest run-dir-selftest
check-suite-run-dirs: ## Fail when a black-box suite names a fixed path under /tmp or ${TMPDIR:-/tmp} instead of keeping per-run files in one mktemp -d directory
	./scripts/ci/check-suite-run-dirs.sh

check-wallclock-elapsed: ## Fail when a black-box suite bounds elapsed time with the wall clock (SECONDS, date +%s, time.time()) instead of a monotonic source
	./scripts/ci/check-wallclock-elapsed.sh

check-wallclock-elapsed-selftest: ## Selftest of check-wallclock-elapsed: each wall-clock form in the bad fixture fires; the good fixture passes
	./scripts/ci/test-wallclock-elapsed.sh

check-suite-run-dirs-selftest: ## Selftest of check-suite-run-dirs: each fixed form in the bad fixture fires; the good fixture passes
	./scripts/ci/test-suite-run-dirs.sh

run-dir-selftest: ## Selftest of scripts/lib/run-dir.sh: success removes the run directory; a failure, a signal (a second one during cleanup too) and timeout keep it
	./scripts/ci/test-run-dir.sh

.PHONY: check-confinement-default check-confinement-default-selftest
check-confinement-default: ## Fail when a script boots a host under RESTACT_ISOLATION=process without the shared RESTACT_WORKER_CONFINEMENT rule (macOS has no Landlock)
	./scripts/ci/check-confinement-default.sh

check-confinement-default-selftest: ## Selftest of the confinement rule (Darwin and Linux, explicit wins) and of its guard against a failing fixture
	./scripts/ci/test-confinement-default.sh

.PHONY: check-release-gate
check-release-gate: ## Guard: no release-artifact Cargo profile sets debug-assertions (self-test first)
	./scripts/check-release-gate-selftest.sh
	./scripts/check-release-gate.sh

.PHONY: check-calibration-inputs check-calibration-inputs-selftest
check-calibration-inputs: ## Guard: results.json's recorded fingerprint of the wasm-runner pair's inputs matches the committed tree
	node examples/wasm-runner/calibration/inputs.mjs --check

check-calibration-inputs-selftest: ## Self-test of the pair-inputs fingerprint (scratch git repos)
	node --test examples/wasm-runner/calibration/inputs.test.mjs

.PHONY: check-sdk-wit
check-sdk-wit: ## Guard the vendored restact-sdk WIT against drift from the canonical wit/ (ADR-0036)
	@for p in wit/*.wit; do \
	  f="$$(basename "$$p")"; \
	  diff -u "$$p" "sdk/rust/wit/$$f" || { echo "ERROR: sdk/rust/wit/$$f drifted from (or is missing vs) wit/$$f — re-copy it"; exit 1; }; \
	done
	@echo "restact-sdk vendored WIT matches the canonical wit/ ($$(ls wit/*.wit | wc -l | tr -d ' ') files)"

.PHONY: sdk-abi-check
sdk-abi-check: ## Diff every SDK and cargo-component example's built component imports/exports against sdk/rust/abi-golden/ (needs wasm-tools, cargo-component; not in CI)
	./scripts/sdk-abi-check.sh

.PHONY: check-abi-goldens
check-abi-goldens: ## Fail when an example has no ABI golden or a golden has no example (+ self-test); builds nothing, so a stale golden is found only by make sdk-abi-check
	./scripts/sdk-abi-check-selftest.sh
	./scripts/sdk-abi-check.sh --goldens

.PHONY: sdk-package-check
sdk-package-check: ## cargo publish --dry-run on sdk/rust, then build word-count-sdk and summarize-sdk against the unpacked package
	./scripts/sdk-package-check.sh

.PHONY: check-rust-snippets
check-rust-snippets: ## Compile the verb-templates and the whole-crate blocks in docs/guides/rust.md against the in-tree SDK (wasm32-wasip2)
	./scripts/check-rust-snippets.sh

.PHONY: sdk-doc
sdk-doc: ## cargo doc for restact-sdk on wasm32-wasip2 with every feature, warnings are errors (what docs.rs builds)
	RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --all-features --target wasm32-wasip2 --manifest-path $(SDK_MANIFEST)

.PHONY: host-doc
host-doc: ## cargo doc for the restactd library with every optional feature, warnings and missing docs are errors
	RUSTDOCFLAGS='-D warnings' cargo doc -p restactd --no-deps --features postgres,otel,openbao

.PHONY: check-wit-contract
check-wit-contract: ## Fail on any wit/ declaration change (the gate checks declarations; comment edits pass it but still need a maintainer's approval); re-bless only a declaration change a maintainer approved with scripts/check-wit-contract.sh --update
	./scripts/check-wit-contract-selftest.sh
	./scripts/check-wit-contract.sh

.PHONY: check-bindings
check-bindings: ## Guard the committed examples/*/src/bindings.rs against drift from the canonical wit/ (regenerates into a throwaway tree; needs cargo-component)
	./scripts/check-bindings.sh

.PHONY: otel-tests-test
otel-tests-test: ## Self-test of scripts/ci/otel-tests.sh's integration-binary selection
	./scripts/ci/test-otel-tests.sh

.PHONY: check-lanes
check-lanes: ## Self-test of the suite-lane manifest scripts/ci/lanes.txt (every black-box suite placed once, every listed script exists, fixed-port and shared-binary suites in lane C, port blocks disjoint) and the per-suite assertion floors (scripts/ci/suite-floors.txt)
	./scripts/ci/test-lanes.sh
	./scripts/ci/test-suite-floors.sh
	./scripts/ci/check-suite-floors.sh

.PHONY: cpu-probe-test
cpu-probe-test: ## Self-test of scripts/ci/cpu-probe.sh on a VM (fake /proc): CPU model, steal, iowait, load, image and tool versions, and the memory counters
	./scripts/ci/test-cpu-probe.sh

.PHONY: check-bare-wait check-bare-wait-selftest
check-bare-wait: ## Fail on a bare `wait` (no pid) or a background job in $(...) with no explicit wait on its pid, in the tracked shell scripts
	./scripts/ci/check-bare-wait.sh

check-bare-wait-selftest: ## Selftest of check-bare-wait: each bare form in testdata/bare-wait fires at its line; waits on pids, comments and look-alike names do not
	./scripts/ci/test-check-bare-wait.sh

.PHONY: ci-classify-test
ci-classify-test: ## Self-test of scripts/ci/classify-changes.sh (docs-only skip) and classify-jobs.sh + the draft flag and pr-draft.sh
	./scripts/ci/test-classify-changes.sh
	./scripts/ci/test-classify-jobs.sh
	./scripts/ci/test-pr-draft.sh
	./scripts/ci/test-last-green-main.sh

.PHONY: bootstrap-test
bootstrap-test: ## Static check that scripts/bootstrap.sh covers the gate tools and installs every tool --locked at its pin, and that mise.toml and the documented install commands match CI
	bash scripts/ci/test-bootstrap.sh

.PHONY: image-check-test
image-check-test: ## Static check of the image scripts' contract and that docker.yml runs them on its build-only path
	bash scripts/ci/test-image-check.sh

.PHONY: release-static
release-static: ## The release tooling's static tests: every scripts/release/*-test.sh except package-check-test.sh (it needs the heavy job's warm CARGO_HOME; `make package-check-test`); no Docker, no network
	@rc=0; for t in scripts/release/*-test.sh; do case "$$t" in */package-check*) continue ;; esac; echo "== $$t"; bash "$$t" || rc=1; done; exit $$rc

.PHONY: image-release-mode-test
image-release-mode-test: ## Release mode of the image scripts: scratch fixture images for image-structure --release, a fake docker for image-boot-smoke --release; needs a docker daemon, port RESTACT_RELMODE_PORT (default 9321)
	bash scripts/ci/test-image-release-mode.sh

# The static gates, shared by ci-static and ci so the two lists cannot drift. adr-check stays out:
# both targets run it LAST, so an ADR typo never hides clippy or test results.
# One gate per line, in LC_ALL=C order, so two pull requests that each add a gate rarely conflict.
# Delete a gate's line, never comment it out: the comment would swallow every line after it.
STATIC_GATES := \
  bootstrap-test \
  check-abi-goldens \
  check-actions-pinned-test \
  check-bare-wait \
  check-bare-wait-selftest \
  check-bin-name \
  check-bindings \
  check-c4 \
  check-calibration-inputs \
  check-calibration-inputs-selftest \
  check-cargo-manifests \
  check-ci-jobs \
  check-civil-copy \
  check-civil-copy-selftest \
  check-cli-buildinfo \
  check-confinement-default \
  check-confinement-default-selftest \
  check-dco-selftest \
  check-deny-legs \
  check-env-namespaces \
  check-env-namespaces-selftest \
  check-fmt-skips-pair \
  check-fmt-skips-pair-selftest \
  check-host-wit \
  check-host-wit-selftest \
  check-image-pins-resolve-test \
  check-image-pins-test \
  check-internal-refs \
  check-internal-refs-selftest \
  check-lanes \
  check-loopback-publish \
  check-loopback-publish-selftest \
  check-make-help \
  check-mktemp \
  check-mktemp-selftest \
  check-no-apt-test \
  check-notices \
  check-old-name \
  check-old-name-selftest \
  check-pins-current-test \
  check-playground-bundle \
  check-playground-bundle-selftest \
  check-playwright-image-test \
  check-pull-image-test \
  check-quickjs-vendor \
  check-release-gate \
  check-runner-routing \
  check-sdk-wit \
  check-seeded-docs \
  check-seeded-docs-selftest \
  check-static-gates \
  check-suite-run-dirs \
  check-suite-run-dirs-selftest \
  check-tmp-leaks \
  check-toolchain-pin \
  check-toolchain-pin-selftest \
  check-verb-types \
  check-version \
  check-wallclock-elapsed \
  check-wallclock-elapsed-selftest \
  check-wit-contract \
  ci-classify-test \
  ci-result-test \
  cpu-probe-test \
  fmt-check \
  image-check-test \
  js-test \
  openapi-validate \
  otel-tests-test \
  quickjs-differential-selftest \
  quickjs-watch-selftest \
  release-static \
  run-dir-selftest \
  update-pins-issue-test \
  workflow-lint

.PHONY: workflow-lint check-runner-routing check-static-gates
check-runner-routing: ## Self-test of the runner-routing guard, then the guard: every job runs on a pinned GitHub-hosted label and has a timeout-minutes
	bash scripts/ci/test-runner-routing.sh
	python3 -I scripts/ci/check-runner-routing.py
.PHONY: ci-result-test check-ci-jobs
ci-result-test: ## Self-test of scripts/ci/ci-result.sh, the final suites job's verdict over the needs context
	bash scripts/ci/test-ci-result.sh
check-ci-jobs: ## Self-test of the ci.yml job-graph guard, then the guard: suites is the verdict over gate, suites-host and suites-lanes; nothing waits on lint-test; every workflow and composite action keeps its network retries
	python3 -I scripts/ci/check-ci-jobs.py --selftest
	python3 -I scripts/ci/check-ci-jobs.py
workflow-lint: ## Self-test of the lint wrapper, then actionlint (+ shellcheck over run: blocks), shellcheck over the composite actions and zizmor, pinned in mise.toml
	bash scripts/ci/test-workflow-lint.sh
	./scripts/ci/workflow-lint.sh

.PHONY: check-deny-legs
check-deny-legs: ## Self-test of the deny-legs guard, then the guard: the deny recipe and ci.yml's supply-chain job run the same cargo-deny legs
	bash scripts/ci/test-deny-legs.sh
	python3 -I scripts/ci/check-deny-legs.py

check-static-gates: ## Self-test of the drift guard, then the guard: every STATIC_GATES entry has a step in ci.yml's static job, bar the two run as raw commands
	bash scripts/ci/test-static-gates.sh
	./scripts/ci/check-static-gates.sh

.PHONY: package-test release-runners js-runner-repro check-actions-pinned-test check-image-pins-test check-image-pins-resolve-test check-image-pins-resolve check-pull-image-test check-playwright-image-test check-no-apt-test sync-image-pins check-toolchain-pin-selftest check-pins-current-test update-pins-issue-test release-runners-test check-host-wit check-host-wit-selftest check-civil-copy check-civil-copy-selftest package-check-test package-check-verify crate-metadata-test
check-actions-pinned-test: ## Self-test of the SHA-pin guard, then the guard on this tree: every third-party `uses:` is a 40-hex SHA
	bash scripts/ci/test-actions-pinned.sh

sync-image-pins: ## Rewrite every copy of a pinned image to the tag and digest Dependabot tracks (after a Dependabot image PR), then check
	bash scripts/ci/check-image-pins.sh --fix

check-image-pins-test: ## Self-test of the image-pin guard, then the guard on this tree: every external image is tag+digest and matches a pin Dependabot watches
	bash scripts/ci/test-image-pins.sh

check-image-pins-resolve-test: ## Offline self-test of the image-pin resolve check and `check-image-pins.sh --list` (recorded registry answers, no network)
	bash scripts/ci/test-image-pins-resolve.sh

check-pull-image-test: ## Offline self-test of scripts/ci/pull-image.sh (mirror first, Docker Hub as fallback) and the c4 recipe that runs what it prints
	bash scripts/ci/test-pull-image.sh

check-image-pins-resolve: ## Ask each registry whether every digest-pinned image is still served (network; the nightly workflow runs it, it is not a static gate)
	bash scripts/ci/check-image-pins-resolve.sh

check-no-apt-test: ## Self-test of the no-apt guard, then the guard on this tree: no workflow step installs from the distro mirrors at run time
	bash scripts/ci/test-no-apt.sh

check-playwright-image-test: ## Self-test of the Playwright image guard, then the guard on this tree: PLAYWRIGHT_IMAGE carries the playwright version docs-site/pnpm-lock.yaml locks, by digest
	bash scripts/ci/test-playwright-image.sh

check-toolchain-pin-selftest: ## Self-test of check-toolchain-pin.sh, incl. the Dockerfile builder == mise.toml Rust version rule
	bash scripts/check-toolchain-pin-selftest.sh

check-civil-copy: ## host/src/civil.rs and cli/src/civil.rs are the same file (two published crates, no shared library)
	bash scripts/check-civil-copy.sh

check-civil-copy-selftest: ## Self-test of check-civil-copy.sh (an edit on either side, a missing file)
	bash scripts/check-civil-copy-selftest.sh

check-host-wit: ## host/wit is a byte-identical copy of wit/ in both directions (a packaged restactd cannot read ../wit)
	bash scripts/check-host-wit.sh

check-host-wit-selftest: ## Self-test of check-host-wit.sh (edited, missing and extra files), plus the real-tree vendoring
	bash scripts/check-host-wit-selftest.sh

package-check: ## Package the four publishable crates on a scratch copy and check file lists + .crate sizes (offline)
	bash scripts/release/package-check.sh

package-check-verify: ## package-check, but cargo also builds each .crate and resolves against crates.io (network; the weekly workflow runs it)
	bash scripts/release/package-check.sh --verify

package-check-test: ## Fixture tests of scripts/release/package-check.sh (file lists and .crate sizes)
	bash scripts/release/package-check-test.sh

crate-metadata-test: ## crates.io publish metadata on every publishable crate (repository, readme, keywords, categories, include)
	bash scripts/release/crate-metadata-test.sh

release-runners: ## Build the JS + Python runners and the wasm-runner pair from the pinned inputs in release/versions.env (Docker); OUT=dist/runners
	bash scripts/release/build-runners.sh $(OUT)

package-test: ## package.sh (names, layout, modes, determinism, fail-closed), check-glibc-floor.sh and smoke.sh contract tests; stub inputs, no build
	bash scripts/release/package-test.sh
	bash scripts/release/check-glibc-floor-test.sh
	bash scripts/release/smoke-test.sh
	bash scripts/release/release-arch-test.sh

.PHONY: release-local
release-local: ## Build the release tarballs into dist/, smoke them and run the verify checks (Linux x86_64/aarch64: Docker manylinux_2_28, native arch only; macOS: native; checksums.txt on Linux x86_64); VERSION=x.y.z (or x.y.z-dev, or a nightly label)
	@test -n "$(VERSION)" || { echo "usage: make release-local VERSION=x.y.z   (or x.y.z-dev)"; exit 2; }
	IMAGES="$(IMAGES)" bash scripts/release/release-local.sh "$(VERSION)"

.PHONY: release-images
release-images: ## Build the slim and -full release images (linux/amd64, Docker, Linux x86_64) from the tarballs `make release-local` left in dist/; VERSION=x.y.z; nothing is pushed
	@test -n "$(VERSION)" || { echo "usage: make release-images VERSION=x.y.z"; exit 2; }
	bash scripts/release/images-local.sh "$(VERSION)"

js-runner-repro: ## SLOW (two cold QuickJS builds): js_runner.wasm is byte-identical from two checkout paths (different lengths, one through a symlink) with hostile host CFLAGS; KEEP=1 keeps the copies
	bash scripts/js-runner-repro-test.sh

release-runners-test: ## Pinned runner build inputs (versions.env, build.Dockerfile runners stage, build-runners.sh, dev-script pin warning); no Docker
	bash scripts/release/build-runners-test.sh

check-pins-current-test: ## Offline self-test of scripts/ci/check-pins-current.sh against recorded registry fixtures
	bash scripts/ci/test-pins-current.sh

update-pins-issue-test: ## Self-test of scripts/ci/update-pins-issue.sh against a stubbed gh: a SKIPPED line or a failed producer never closes the issue
	bash scripts/ci/test-update-pins-issue.sh

.PHONY: quickjs-watch quickjs-watch-selftest check-quickjs-vendor quickjs-upstream-test quickjs-differential quickjs-differential-selftest quickjs-memlimit-asan
quickjs-upstream-test: ## SLOW, opt-in: quickjs-ng's own tests on upstream + the patch series, under ASan/UBSan (UPDATE_TEST262=1 adds test262; ADR-0182)
	bash scripts/quickjs-upstream-test.sh

quickjs-differential: ## SLOW, opt-in: the T5a corpus on the pristine and the patched runner must agree, and the cost corpus's overhead of the per-side median fuel over eight heap offsets within budget (UPDATE=1 rewrites the goldens from the pristine build; ADR-0182)
	bash scripts/quickjs-differential.sh

quickjs-differential-selftest: ## Self-test of the cost gate of scripts/quickjs-differential.sh (median over heap offsets, budgets, named limits, exact controls) against fixture tables; builds no runner
	bash scripts/quickjs-differential-selftest.sh

quickjs-memlimit-asan: ## SLOW, opt-in: the memory-limit cells (a failed allocation at every point) on the vendored engine under ASan/UBSan; needs clang (CC overrides)
	bash examples/js-runner/quickjs/tests/memlimit/run.sh

quickjs-watch: ## Compare the vendored quickjs-ng version with upstream security advisories (needs gh + network)
	./scripts/quickjs-watch.sh

quickjs-watch-selftest: ## Self-test of scripts/quickjs-watch.sh against fixture advisories
	./scripts/quickjs-watch-selftest.sh

check-quickjs-vendor: ## Guard: the vendored rquickjs-sys is the sha256-pinned crate + patches/ + crate-patches/ (self-test, then the real tree; ADR-0182)
	bash scripts/quickjs-vendor-selftest.sh
	bash scripts/quickjs-vendor.sh --check

# Compiles restactd, so it is a lint-test gate, not a static one.
ci: host-doc

.PHONY: ci-static
ci-static: $(STATIC_GATES) adr-check ## CI's `static` job (always runs): the guards that build no workspace crate (release-static compiles two throwaway probe crates) and need no Docker

# Separate prerequisite lines keep the long `ci:` and `clippy-guests` recipes untouched.
clippy-guests: clippy-wasm-runner
ci: test-wasm-runner

.PHONY: ci
ci: $(STATIC_GATES) package-check-test check-unsafe clippy clippy-features clippy-guests test-members sdk-doc sdk-package-check check-rust-snippets host-tests test-runners deny secrets-scan notices-fingerprint-check plugins-check adr-check ## Run most of the CI gate set (static + lint-test + the suites-host job's tests + supply-chain + plugins) locally; `make ci-otel` adds the otel test leg

##@ Black-box suites (each starts its own host; exit non-zero on failure)
.PHONY: smoke
smoke: ## spike-smoke: ~290-assertion security spine (set RESTACT_REQUIRE_JS=1 RESTACT_REQUIRE_PY=1 to require the tiers)
	./scripts/spike-smoke.sh

.PHONY: conformance
conformance: ## Full conformance suite, both executor backends (in-process + process-isolation)
	./scripts/conformance-test.sh

.PHONY: cli-test
cli-test: ## The `restact` CLI: context, discover, deploy/call/ls/get/put/rm, exit codes, --version + a hostile-server fixture (no redirect, escapes sanitized, body capped), both backends
	./scripts/cli-test.sh

.PHONY: check-env-namespaces
check-env-namespaces: ## Guard: the host and the client crate read disjoint RESTACT_* names, and the host reads no RESTACT_MCP_*
	python3 scripts/check-env-namespaces.py

.PHONY: check-env-namespaces-selftest
check-env-namespaces-selftest: ## Contract test for check-env-namespaces: each defect fires, prose mentions do not
	./scripts/check-env-namespaces-selftest.sh

.PHONY: check-dco-selftest
check-dco-selftest: ## Self-test of the DCO sign-off check (scripts/ci/check-dco.sh): unsigned, mismatched, merge and Dependabot cases
	./scripts/ci/test-check-dco.sh

.PHONY: check-playground-bundle
check-playground-bundle: ## Guard: examples/playground/ holds only the playground bundle (make playground serves the directory whole)
	./scripts/check-playground-bundle.sh

.PHONY: check-playground-bundle-selftest
check-playground-bundle-selftest: ## Contract test for check-playground-bundle: a build directory, a stray file, a symlink and a nested example each fail
	./scripts/check-playground-bundle-selftest.sh

.PHONY: check-seeded-docs
check-seeded-docs: ## Guard: every page docs/restact-seed.json seeds exists under docs/ with the title its heading gives
	python3 scripts/check-seeded-docs.py

.PHONY: check-seeded-docs-selftest
check-seeded-docs-selftest: ## Contract test for check-seeded-docs: a missing page, a drifted title, an entry that reads another file, a page with no heading and a page listed twice each fail
	./scripts/check-seeded-docs-selftest.sh

.PHONY: check-cli-buildinfo
check-cli-buildinfo: ## Guard: cli/build/buildinfo.rs is identical to host/build/buildinfo.rs
	./scripts/check-cli-buildinfo.sh

.PHONY: auth-test
auth-test: ## Auth + authorization (HS256 bearer, canonical policy matchers, runs-as-caller)
	./scripts/auth-test.sh

.PHONY: oidc-test
oidc-test: ## Generic OIDC/JWKS verification over a live local JWKS server (ADR-0026 Phase 2; needs node)
	./scripts/oidc-test.sh

.PHONY: quota-test
quota-test: ## Per-tenant invocation/compute quotas, fail-closed
	./scripts/quota-test.sh

.PHONY: quota-deploy-test
quota-deploy-test: ## A deploy refused after validation work is debited like an accepted one
	./scripts/quota-deploy-test.sh

.PHONY: component-limits-test
component-limits-test: ## Deploy refuses a component over the function cap before compiling, and GC types (externref), both backends
	./scripts/component-limits-test.sh

.PHONY: compile-ceiling-test
compile-ceiling-test: ## Deploy compiles in a child under a memory ceiling and CPU limit: scheduler, charge, deadline, abandoned requests, boot probe, both backends
	./scripts/compile-ceiling-test.sh

.PHONY: isolation-test
isolation-test: ## Per-request process-isolation backend (RESTACT_ISOLATION=process)
	./scripts/isolation-test.sh

.PHONY: worker-env-test
worker-env-test: ## The isolation worker's environment is rebuilt from an allowlist
	./scripts/worker-env-test.sh

.PHONY: object-binding-test
object-binding-test: ## Object-binding modes (implicit/strict) + DELETE cascade, both backends (ADR-0030)
	./scripts/object-binding-test.sh

.PHONY: http-verbs-test
http-verbs-test: ## HTTP verbs in composition, registrations and accessors, the SDK world, the http switch off after a restart, Idempotency-Key claim fate, both backends (ADR-0161; needs the py runner)
	./scripts/http-verbs-test.sh

.PHONY: webhook-test
webhook-test: ## Webhook verification (ADR-0161): signed deliveries, replay, claims, refusals, limits, key rotation, both backends; needs the JS runner
	./scripts/webhook-test.sh

.PHONY: accessor-test
accessor-test: ## Object policy ($policy) + property inheritance + accessor-verb dispatch, both backends (ADR-0031)
	./scripts/accessor-test.sh

.PHONY: source-validate-test
source-validate-test: build ## Deploy-time source validation budget: a ~250 KiB valid JS/Python source deploys, a timeout is 503 + Retry-After, a bad RESTACT_SOURCE_VALIDATE_WALL_MS refuses boot, both backends
	./scripts/source-validate-test.sh

.PHONY: lifecycle-test
lifecycle-test: ## Lifecycle hooks (onCreate/onChange/onDelete) on data-plane PUT/DELETE, both backends (ADR-0035)
	./scripts/lifecycle-test.sh

.PHONY: schedule-test
schedule-test: ## Schedules + topic subscriptions as registered resources, both backends (ADR-0045)
	./scripts/schedule-test.sh

.PHONY: publish-policy-test
publish-policy-test: build ## Who may publish to a topic (ADR-0223): an object's publish list, its code: entries and the host's default, both backends
	./scripts/publish-policy-test.sh

.PHONY: object-delete-test
object-delete-test: build ## Verb-side object delete and remove-bytes over HTTP, both backends and binding modes
	./scripts/object-delete-test.sh

.PHONY: cas-test
cas-test: build ## Object plane, both backends: If-Match + obj.setAtIf CAS (ADR-0061), obj.path() self-path (ADR-0080), atomic-invocation (ADR-0046), property removal (ADR-0127), object-capability parity, policy inheritance (ADR-0062), governed creation (ADR-0085), refusal-detail identity scrub
	./scripts/cas-test.sh

.PHONY: verb-contract-test
verb-contract-test: build ## Verb boundary, both backends: attested host codes (ADR-0147), invocation write scope (ADR-0187), the http switch off after a restart, fenced records under isolation, the object path cap, queued JS promise work, the playground CORS preset (needs both runners)
	./scripts/verb-contract-test.sh

.PHONY: query-test
query-test: build ## Verb-tier object query (obj.query): order/predicate pushdown, cursor paging, per-call limit cap, ACL parity, both backends (ADR-0071)
	./scripts/query-test.sh

.PHONY: transport-test
transport-test: build ## Host allowlist + cross-origin checks + non-loopback bind interlock, both backends (ADR-0117)
	./scripts/transport-test.sh

.PHONY: replay-floor-test
replay-floor-test: build ## Event replay stops at an authorization change: policy, ancestor policy (changed or deleted) and reown (online and offline), the gap rule, durable restart, both backends (ADR-0158)
	./scripts/replay-floor-test.sh

.PHONY: seed-test
seed-test: build ## Startup seeding (RESTACT_SEED_DIRS): records, restart, tenant protection, plan errors, optional skips, reset, the repository bundles, both backends (ADR-0193)
	./scripts/seed-test.sh

.PHONY: lent-authority-test
lent-authority-test: build ## Lent authority (ADR-0196): below a runs_as=owner switch, a hook root or in a schedule or subscription firing, a verb runs only code its owner wrote with a full-authority credential; 503 unavailable or 403 delegation-bound otherwise, both backends
	./scripts/lent-authority-test.sh

.PHONY: refuse-subject-test
refuse-subject-test: build ## Refused subjects (ADR-0225): what `restactd subject refuse` does on a running server and `allow` undoes, for sign-in, delegation, registrations, hooks, owner-run verbs, streams and running calls, both backends
	./scripts/refuse-subject-test.sh

.PHONY: py-parity-test
py-parity-test: build ## Python-tier parity with JS: obj.path/query/set_at_if + caller.invoker/actor, both backends
	./scripts/py-parity-test.sh

.PHONY: body-deadline-test
body-deadline-test: build ## Request-body transfer deadline: a trickled body is cut on every route incl. the SSE-subscribe shape, permits returned, bodyless stream stays exempt, both backends
	./scripts/body-deadline-test.sh

.PHONY: connection-limit-test
connection-limit-test: build ## Connection bounds: open-connection cap (reset at accept), header-read and send-stall deadlines, head limit, open-file raise, loopback probe listener, boot refusals; both backends
	./scripts/connection-limit-test.sh

.PHONY: body-budget-test
body-budget-test: build ## Per-node request-body byte budget (RESTACT_MAX_INFLIGHT_BODY_BYTES): 503 when full, bodiless requests exempt, async inputs stay charged, off switch, boot refusal of malformed limit variables, both backends
	./scripts/body-budget-test.sh

.PHONY: read-limit-test
read-limit-test: build ## Blocking-read limiter (RESTACT_MAX_BLOCKING_READS): 503 when full, the permit outlives a dropped client, the anonymous share (429), off switch, boot lines and refusals, both backends
	./scripts/read-limit-test.sh

.PHONY: response-budget-test
response-budget-test: build ## Per-node response byte budget (RESTACT_MAX_INFLIGHT_RESPONSE_BYTES): 503 for a safe response that does not fit, unsafe waits, SSE replay charged, off switch, boot refusal, both backends
	./scripts/response-budget-test.sh

.PHONY: pairwise-identity-test
pairwise-identity-test: ## Pairwise caller identity: key lifecycle, refusals, identity-key create, restore, set-subject, both backends (ADR-0173)
	./scripts/pairwise-identity-test.sh

.PHONY: checkpoint-test
checkpoint-test: ## Durable store: restart persistence (ADR-0016), checkpoints (POST /admin/checkpoint, ADR-0048) and clean-reset (POST /admin/reset, ADR-0047): gating, @host events, restore drill, wipe + reseed, both backends
	./scripts/checkpoint-test.sh

.PHONY: postgres-test
postgres-test: ## PostgreSQL active-active backend: two-node + isolation + propagation (ADR-0050; needs docker, builds --features postgres)
	./scripts/postgres-test.sh

.PHONY: bench
bench: ## Informational invocation micro-benchmark (needs oha; not pass/fail)
	./scripts/bench-invoke.sh

.PHONY: bench-isolation
bench-isolation: ## Informational isolation-startup envelope vs verb, digest and object counts, per phase (RESULTS=dir; not pass/fail)
	./scripts/bench-isolation.sh $(or $(RESULTS),target/bench-isolation-results)

.PHONY: suites
suites: build-runners build-examples ## CI's suites-host and suites-lanes jobs: host tests, then every black-box suite from scripts/ci/lanes.txt (serial; RESTACT_LANES=3 runs three concurrent lanes), the mcp bridge suites and plugins-e2e included
	scripts/ci/host-tests.sh
	scripts/ci/lanes.sh

.PHONY: egress-test
egress-test: build ## Mediated outbound calls (ADR-0094): interlock, birth rule, a credentialed round trip + the D7 planes, both backends
	./scripts/egress-test.sh

.PHONY: llm-test
llm-test: build ## The llm capability against a stub provider on loopback: dropped content, joined text, stop reason, the missing grant; in-process, needs both runners
	./scripts/llm-test.sh

.PHONY: native-test
native-test: build ## Native (host-implemented) verbs + register_route custom routes, both backends (ADR-0052)
	./scripts/native-test.sh

.PHONY: binary-test
binary-test: build ## Binary/blob object values + object.get-bytes, both backends (ADR-0053)
	./scripts/binary-test.sh

.PHONY: mcp-black-box
mcp-black-box: build ## `restact mcp` bridge black-box suites (cli/scripts/mcp/m0-core.sh, m4-transport.sh, m7-data-blobs.sh, m9-admin-reg.sh, m10-auth-delegation.sh, m14-http-verbs.sh); needs the JS runner (make build-js-runner)
	cargo build -p restact
	$(MAKE) mcp-black-box-run

.PHONY: mcp-black-box-run
mcp-black-box-run: ## The mcp suites WITHOUT any cargo build (scripts/ci/lanes.sh lane C; the binaries must already exist)
	@for s in $(MCP_SUITES); do echo "== cli/scripts/mcp/$$s =="; bash cli/scripts/mcp/$$s.sh || exit 1; done

##@ Agent plugins (plugins/ — Claude Code marketplace + Codex/Cursor skills)
.PHONY: plugins-sync
plugins-sync: ## Re-vendor canonical files into plugins/ per tools/vendored.manifest
	./plugins/tools/sync-vendored.sh

.PHONY: plugins-check
plugins-check: plugins-lint plugins-sources-check ## Lint the agent skills + vendored-copy drift + the distilled-sources review gate over this branch's commits (needs origin/main)

.PHONY: plugins-lint
plugins-lint: ## Lint the agent skills (frontmatter/paths/budgets; needs python3 + PyYAML) + shellcheck + vendored-copy drift + the plugin fixture tests
	./plugins/tools/sync-vendored.sh
	@git diff --exit-code -- plugins/ || { echo "ERROR: vendored plugin copies drifted — commit the result of 'make plugins-sync'"; exit 1; }
	./plugins/tools/lint-skills.sh

# A canonical doc behind a distilled cheat-sheet needs a sheet edit or a Plugins-Reviewed: trailer in the
# same range. PLUGINS_RANGE defaults to this branch's commits since origin/main; CI passes the PR or push range.
.PHONY: plugins-sources-check
plugins-sources-check: ## Fail when a mapped canonical doc changed in PLUGINS_RANGE (default: since origin/main) with no sheet edit or Plugins-Reviewed: trailer
	@if [ -n "$(PLUGINS_RANGE)" ]; then ./plugins/tools/check-sources-reviewed.sh "$(PLUGINS_RANGE)"; \
	else \
	  base=$$(git merge-base origin/main HEAD 2>/dev/null) || { echo "ERROR: no origin/main to compare against (git fetch origin main), or pass PLUGINS_RANGE=<revision range>"; exit 2; }; \
	  ./plugins/tools/check-sources-reviewed.sh "$$base..HEAD"; \
	fi

.PHONY: plugins-sources-check-test
plugins-sources-check-test: ## Test plugins/tools/check-sources-reviewed.sh and ci-sources-range.sh (the distilled-sources review gate) against throwaway git repos
	./plugins/tools/test-check-sources-reviewed.sh
	./plugins/tools/test-ci-sources-range.sh

.PHONY: plugins-e2e
plugins-e2e: ## Drive the client plugin's restact CLI commands end-to-end against a locally built host (needs the JS runner: make build-js-runner)
	./scripts/plugins-e2e.sh

##@ Docs
.PHONY: adr-index-test
adr-index-test: ## Test the ADR index/lint generator against fixtures (scripts/adr-index.py)
	./scripts/test-adr-index.sh

.PHONY: adr-check
adr-check: adr-index-test ## Lint ADR frontmatter + verify the generated README index
	python3 scripts/adr-index.py --check

.PHONY: adr-index
adr-index: ## Regenerate the ADR README index (spec/decisions/README.md)
	python3 scripts/adr-index.py --write

##@ Docker
# The commit `restactd --version` reports; the image build has no .git (restact#478).
BUILD_COMMIT = $(shell c=$$(git rev-parse HEAD 2>/dev/null) && { git diff --quiet HEAD 2>/dev/null && echo $$c || echo $$c-dirty; })
DOCKER_COMMIT_ARG := --build-arg RESTACT_BUILD_COMMIT=$(BUILD_COMMIT)

.PHONY: docker-build
docker-build: ## Build the image $(IMAGE):$(TAG) (both JS + Python tiers)
	docker build $(DOCKER_COMMIT_ARG) -t $(IMAGE):$(TAG) .

.PHONY: docker-build-core
docker-build-core: ## Build a lighter image with no scripting tiers (fast iteration)
	docker build $(DOCKER_COMMIT_ARG) --build-arg WITH_JS=false --build-arg WITH_PY=false -t $(IMAGE):$(TAG)-core .

.PHONY: docker-build-pg
docker-build-pg: ## Build the image with the optional PostgreSQL backend (ADR-0050; tag -pg)
	docker build $(DOCKER_COMMIT_ARG) --build-arg WITH_PG=true -t $(IMAGE):$(TAG)-pg .

# IMAGE with a tag (restactd:x, ghcr.io/o/restactd:1) is used as given; a bare repository gets :$(TAG).
IMAGE_CHECK_REF = $(if $(findstring :,$(notdir $(IMAGE))),$(IMAGE),$(IMAGE):$(TAG))
.PHONY: image-check
image-check: ## Structure + boot smoke of a built image: make image-check IMAGE=<ref> (default $(IMAGE):$(TAG)); port RESTACT_IMAGE_SMOKE_PORT (default 9311)
	bash scripts/ci/image-structure.sh $(IMAGE_CHECK_REF)
	bash scripts/ci/image-boot-smoke.sh $(IMAGE_CHECK_REF)

# The image has no authentication, so it starts only with RESTACT_ALLOW_UNAUTHENTICATED_BIND, and
# docker-run passes that only while PORT publishes on loopback. A wider PORT is refused at boot.
DOCKER_RUN_UNAUTH = $(if $(filter 127.0.0.1:% [::1]:%,$(PORT)),-e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1)
# The bundles the image ships under /app, by absolute path so the value does not depend on the container's working directory.
DOCKER_SEED_DIRS = /app/examples:/app/docs
# The playground (make playground, on 9160) calls the container's published port across origins.
DOCKER_CORS = -e RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160

.PHONY: docker-run
docker-run: ## Run the image in the foreground, $(PORT) -> 8080 (default loopback only; it has no authentication, so a PORT beyond loopback such as 0.0.0.0:8080 is refused at boot; the image answers only to Host localhost, 127.0.0.1 and [::1] by default; set RESTACT_ALLOWED_HOSTS in the container environment for other names), persisting to volume $(DATA_VOL), with the example content, the playground's origin admitted and no authentication
	docker run --rm -p $(PORT):8080 -v $(DATA_VOL):/data -e RESTACT_SEED_DIRS=$(DOCKER_SEED_DIRS) $(DOCKER_CORS) $(DOCKER_RUN_UNAUTH) --name $(CONTAINER) $(IMAGE):$(TAG)

.PHONY: docker-run-d
docker-run-d: ## Run the image detached, with the example content, the playground's origin admitted and no authentication
	docker run -d -p $(PORT):8080 -v $(DATA_VOL):/data -e RESTACT_SEED_DIRS=$(DOCKER_SEED_DIRS) $(DOCKER_CORS) $(DOCKER_RUN_UNAUTH) --name $(CONTAINER) $(IMAGE):$(TAG)

.PHONY: docker-logs
docker-logs: ## Tail logs of the running container
	docker logs -f $(CONTAINER)

.PHONY: docker-build-debug
docker-build-debug: ## Build a LOCAL-ONLY debug variant ($(IMAGE):$(TAG)-debug, distroless debug-nonroot with busybox; never published): docker run --rm -it --entrypoint sh $(IMAGE):$(TAG)-debug
	docker build $(DOCKER_COMMIT_ARG) --build-arg RUNTIME_BASE=runtime-debug-base -t $(IMAGE):$(TAG)-debug .

.PHONY: docker-stop
docker-stop: ## Stop + remove the running container
	-docker rm -f $(CONTAINER)

.PHONY: docker-push
docker-push: ## Push $(IMAGE):$(TAG) (login first: echo $$CR_PAT | docker login ghcr.io -u <user> --password-stdin)
	docker push $(IMAGE):$(TAG)

.PHONY: docker-clean
docker-clean: docker-stop ## Stop the container and remove the local image
	-docker rmi $(IMAGE):$(TAG)

##@ Housekeeping
.PHONY: clean
clean: ## cargo clean the workspace (host build artifacts; leaves example/runner targets)
	cargo clean

.PHONY: help
help: ## Show this help
	@awk 'BEGIN {FS = ":.*##"; printf "\nREST:ACT — make targets\n  usage: make \033[36m<target>\033[0m\n"} \
		/^[a-zA-Z0-9_-]+:.*?##/ { printf "  \033[36m%-20s\033[0m %s\n", $$1, $$2 } \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) }' $(MAKEFILE_LIST)
	@printf "\nvars: IMAGE=%s TAG=%s PORT=%s DATA_VOL=%s\n" "$(IMAGE)" "$(TAG)" "$(PORT)" "$(DATA_VOL)"

##@ Docs site
# The public documentation site (Astro Starlight) in docs-site/. Pages are copied from docs/ by
# docs-site/scripts/sync-content.mjs; the C4 diagrams are generated from the source and the
# module references gen-c4.mjs counts. None of these targets is part of `make ci`: they need Docker
# and a Chromium for Playwright, which the CI image does not carry (.github/workflows/docs-site.yml
# runs them, with DOCS_SITE_IN_IMAGE=1).
# Gotcha: an inline `#` comment on a `?=` line bakes trailing whitespace into the value, so every
# comment in this block sits on its own line.

# Pinned by digest, the same image a downstream embedder's docs gate uses. The c4 recipes run the ref that
# scripts/ci/pull-image.sh prints: Docker Hub's anonymous limit fails pulls on shared CI runners.
STRUCTURIZR_IMAGE ?= structurizr/structurizr:2026.10.26@sha256:8aebde645a7cc8d3b9e1e774cd6d75a84ce45d74ae70eb783876182fe7db31a2
# The image the Astro build runs in when DOCS_SITE_IN_IMAGE is set (CI). The browser and its system
# libraries then come from a registry, not apt, so a distro-mirror outage cannot fail the gate. The
# version in the tag must equal `playwright` in docs-site/pnpm-lock.yaml (make check-playwright-image-test).
PLAYWRIGHT_IMAGE := mcr.microsoft.com/playwright:v1.66.1-noble@sha256:6e51ecafc37cbc4a35e851b5610767561f89e7f0de7d2e91032b74a24f854199
# Empty (the default): Chromium on the host, which `docs-site-browser` downloads. Non-empty: the
# Astro build, the one step that draws diagrams, runs in PLAYWRIGHT_IMAGE. The image carries its own Node,
# which differs from the Node 24 mise pins; a Playwright bump can change it.
DOCS_SITE_IN_IMAGE ?=
C4_DIR := docs-site/build/c4
# The model is committed (docs/architecture/c4/workspace.dsl); make check-c4 fails on drift.
C4_DSL := docs/architecture/c4/workspace.dsl
# C4_EXPORT=skip renders placeholders instead of diagrams (no Docker); docs-site-check refuses it.
C4_EXPORT ?= run
C4_LOCAL_PORT ?= 9190
DOCS_SITE_PORT ?= 9191
# The deployed shape; the Pages workflow overrides both from actions/configure-pages.
DOCS_SITE ?= https://restact.github.io
DOCS_BASE ?= /restactd
# Tag or branch the source links point at; empty means main. docs-site-sync reads it on the host, ahead of the
# container, so it is not forwarded there. The release workflow sets it to the release tag.
DOCS_REF ?=
export DOCS_SITE DOCS_BASE DOCS_REF

# Installed by a stamp rule: a warm node_modules never reinstalls. The lockfile (not package.json)
# is the prerequisite because --frozen-lockfile treats it as the contract.
docs-site/node_modules/.make-stamp: docs-site/pnpm-lock.yaml
	cd docs-site && pnpm install --frozen-lockfile
	touch docs-site/node_modules/.make-stamp

# Mermaid fences are drawn by a headless Chromium even with C4_EXPORT=skip. A no-op in image mode, which
# carries its own; otherwise it needs the installed playwright, and exits 0 offline once the browser is cached.
.PHONY: docs-site-browser
docs-site-browser: docs-site/node_modules/.make-stamp
	$(if $(strip $(DOCS_SITE_IN_IMAGE)),@:,cd docs-site && pnpm exec playwright install chromium)

.PHONY: docs-site-install
docs-site-install: docs-site/node_modules/.make-stamp docs-site-browser ## Install the docs site's dependencies (pnpm, frozen lockfile) and, on the host, Chromium

.PHONY: c4-gen
c4-gen: ## Regenerate the committed Structurizr DSL (docs/architecture/c4/workspace.dsl) from the source tree; commit the result
	node docs-site/scripts/gen-c4.mjs --out $(C4_DSL)

.PHONY: check-c4
check-c4: ## Drift guard: regenerate the C4 DSL in memory and diff it against the committed docs/architecture/c4/workspace.dsl; also fails on a subsystem note that lists a missing path (Node only, no Docker; one of the static gates)
	node docs-site/scripts/gen-c4.mjs --check

.PHONY: c4-validate
c4-validate: ## Validate the committed DSL with Structurizr (Docker)
	img="$$(bash scripts/ci/pull-image.sh $(STRUCTURIZR_IMAGE))" && docker run --rm --user "$$(id -u):$$(id -g)" -v "$(CURDIR):/repo" "$$img" validate -workspace /repo/$(C4_DSL)

.PHONY: c4-export
c4-export: ## Export the committed DSL's views to Mermaid files under docs-site/build/c4 (Docker)
	@# A view that no longer exists must not survive from an earlier export.
	rm -f $(C4_DIR)/structurizr-*.mmd $(C4_DIR)/structurizr-*.svg
	mkdir -p $(C4_DIR)
	img="$$(bash scripts/ci/pull-image.sh $(STRUCTURIZR_IMAGE))" && docker run --rm --user "$$(id -u):$$(id -g)" -v "$(CURDIR):/repo" "$$img" export -workspace /repo/$(C4_DSL) -format mermaid -output /repo/$(C4_DIR)

.PHONY: c4-local
c4-local: ## Browse the C4 model in Structurizr local on C4_LOCAL_PORT (default 9190; Docker; dev convenience)
	mkdir -p $(C4_DIR) && cp $(C4_DSL) $(C4_DIR)/workspace.dsl
	@# 8080 is the image's own listener. --user is required: the image runs as a non-root uid, and
	@# local writes a .structurizr/ state directory into the mount.
	img="$$(bash scripts/ci/pull-image.sh $(STRUCTURIZR_IMAGE))" && docker run --rm -i --user "$$(id -u):$$(id -g)" -p 127.0.0.1:$(strip $(C4_LOCAL_PORT)):8080 -v "$(CURDIR)/$(C4_DIR):/usr/local/structurizr" "$$img" local

.PHONY: docs-site-sync
docs-site-sync: docs-site/node_modules/.make-stamp $(if $(filter run,$(strip $(C4_EXPORT))),c4-export) ## Copy docs/ into docs-site/src/content/docs via the manifest (C4_EXPORT=skip renders diagram placeholders)
	cd docs-site && pnpm run sync $(if $(filter skip,$(strip $(C4_EXPORT))),--c4-missing placeholder)

.PHONY: docs-site
docs-site: docs-site-sync docs-site-browser ## Build the docs site into docs-site/dist, logging to docs-site/build.log
	@# The image runs as the caller with the workspace at the same path, so the host's node_modules resolve unchanged.
	@# Only the variables the build reads cross into the container, by name.
	set -o pipefail; $(if $(strip $(DOCS_SITE_IN_IMAGE)),docker run --rm -u "$$(id -u):$$(id -g)" -e HOME=/tmp -e npm_config_update_notifier=false -e DOCS_SITE -e DOCS_BASE -v "$$PWD:$$PWD" -w "$$PWD/docs-site" $(PLAYWRIGHT_IMAGE) npm run build,(cd docs-site && pnpm run build)) 2>&1 | tee docs-site/build.log

.PHONY: docs-site-dev
docs-site-dev: docs-site-sync docs-site-browser ## Serve the docs site with live reload on DOCS_SITE_PORT (default 9191; full-size diagram links answered from the page)
	cd docs-site && pnpm run dev --host 127.0.0.1 --port $(strip $(DOCS_SITE_PORT))

# The full-size diagram files are written by a build step, so only a build serves them; `astro dev`
# answers those links from its page renders (docs-site/src/plugins/diagram-files.mjs).
.PHONY: docs-site-preview
docs-site-preview: ## Build the site with the Docker C4 diagrams, then serve dist on DOCS_SITE_PORT (default 9191, loopback)
	@test "$(strip $(C4_EXPORT))" = run || { echo "docs-site-preview serves real diagrams: drop C4_EXPORT=skip" >&2; exit 1; }
	$(MAKE) docs-site
	cd docs-site && pnpm run preview --host 127.0.0.1 --port $(strip $(DOCS_SITE_PORT))

.PHONY: docs-site-check
docs-site-check: ## The docs gate: C4 drift + validate + export, sync, build, selftests, theme contrast, image/anchor/raw-HTML guards, leak scan and structure check of dist (Docker; refuses C4_EXPORT=skip)
	@test "$(strip $(C4_EXPORT))" = run || { echo "docs-site-check never runs on placeholders: drop C4_EXPORT=skip" >&2; exit 1; }
	$(MAKE) check-c4 c4-validate c4-export docs-site
	cd docs-site && pnpm test && pnpm -s contrast --check
	node docs-site/scripts/check-images.mjs
	node docs-site/scripts/check-no-innerhtml.mjs --dir docs-site
	node docs-site/scripts/check-docs-anchors.mjs
	node docs-site/scripts/check-public-leaks.mjs --dir docs-site/dist
	node docs-site/scripts/check-site-build.mjs --dist docs-site/dist --manifest docs-site/content.manifest.json --build-log docs-site/build.log --repo-root .
