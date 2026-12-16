PYTHON = uv run -- python
RUST = uv run --no-sync --
RUST_HOST_TARGET ?= $(shell rustc -vV | sed -n 's/^host: //p')
FUZZ_TARGET ?= validate_qir
FUZZ_RUN_ARGS ?= -max_total_time=30
# Keep this list in sync with `.github/workflows/robustness.yml` `jobs.fuzz-targets`.
FUZZ_ALL_TARGETS := declared_qis_calls entry_contracts get_entry_attributes mutated_fixture_bitcode mutated_fixture_contracts parse_wasm_functions qir_ll_to_bc qir_to_qis result_index_contracts validate_fixture_with_wasm validate_qir

.PHONY: compile
# Usage:
# make compile FILE=tests/data/adaptive.ll
compile:
	$(RUST) cargo run -- $(FILE)

.PHONY: lint
lint:
	$(RUST) uvx prek run --all-files
	uvx ty check --python "$$(uv python find)"

.PHONY: test
test:
	$(RUST) cargo nextest run --all-targets --all-features
	$(PYTHON) tests/test_main.py

.PHONY: audit
audit:
	cargo audit

.PHONY: mutants
mutants:
	NEXTEST_PROFILE=mutants $(RUST) cargo mutants --package qir-qis --all-features --test-tool nextest --minimum-test-timeout 60

.PHONY: fuzz
fuzz:
	cargo +nightly fuzz run --target $(RUST_HOST_TARGET) $(FUZZ_TARGET) -- $(FUZZ_RUN_ARGS)

.PHONY: fuzz-all
fuzz-all:
	@for target in $(FUZZ_ALL_TARGETS); do \
		cargo +nightly fuzz check --target $(RUST_HOST_TARGET) "$$target" || exit 1; \
		cargo +nightly fuzz run --target $(RUST_HOST_TARGET) "$$target" -- -max_total_time=15 || exit 1; \
	done

.PHONY: sim
# make sim FILE=tests/data/adaptive.ll
sim:
	$(PYTHON) main.py $(FILE)

.PHONY: dis
dis:
	llvm-dis $(FILE)

.PHONY: stubs
stubs:
	$(RUST) cargo run --bin stub_gen
	uvx prek run --files qir_qis.pyi || true
	uvx ruff check qir_qis.pyi --fix

# The infinite loop is a valid translation fixture, but cannot be simulated.
.PHONY: all_files
all_files: SHELL := /bin/bash
all_files:
	@set -eo pipefail; \
	find tests/data -type f -name '*.ll' ! -name '*.qis.ll' \
		\( ! -path '*/bad/*' $(if $(filter compile,$(TARGET)),-o -name 'inf_loop.ll') \) \
		-print | LC_ALL=C sort | { \
		count=0; \
		while IFS= read -r file; do \
			$(MAKE) $(TARGET) FILE="$$file" </dev/null; \
			count=$$((count + 1)); \
		done; \
		echo "$(TARGET): $$count fixtures"; \
		test "$$count" -gt 0; \
	}

.PHONY: allsim
allsim:
	uv sync
	$(MAKE) TARGET=sim all_files

.PHONY: allcompile
allcompile:
	$(MAKE) TARGET=compile all_files
