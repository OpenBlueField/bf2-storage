# Local development for bf2-storage.
#
# Everything runs in Docker, so the host needs no Rust toolchain -- the same
# setup as bf2-tool. The binary runs on the DPU, so the default build is
# aarch64; TARGET=x86_64-unknown-linux-gnu builds one for this host (handy for
# `config check`).
#
#     make build             build out/bf2-storage for the DPU
#     make test              run the unit tests
#     make check             tests + both targets, static-checked
#     make deploy            copy out/bf2-storage to the DPU
#
# Builds are incremental: the cargo registry and target dir live in Docker
# build caches. `make clean-cache` drops them.

SHELL       := /bin/bash
.SHELLFLAGS := -o pipefail -c

DOCKER ?= docker
OUT    ?= out
TARGET ?= aarch64-unknown-linux-gnu
BIN     = $(OUT)/bf2-storage
# Where `make deploy` copies the binary: rshim network by default, or the
# DPU's out-of-band port.
DPU    ?= root@192.168.100.2

TARGETS = aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu

BUILD = $(DOCKER) buildx build --progress plain
# BuildKit prefixes every line with "#14 6.851 "; drop it so cargo's own output
# and the test results read normally.
STRIP = sed -E 's/^\#[0-9]+ +([0-9]+\.[0-9]+ )?//'

.PHONY: help build test check deploy shell clean clean-cache

help:
	@echo "bf2-storage -- local development (no host Rust toolchain needed)"
	@echo
	@echo "  make build          Build $(TARGET) -> $(BIN)"
	@echo "  make test           Run the unit tests"
	@echo "  make check          Everything CI will run: tests + both targets, static-checked"
	@echo "  make deploy         Build, then copy to $(DPU):/usr/local/sbin/bf2-storage"
	@echo "  make shell          Interactive shell in the build container"
	@echo "  make clean          Remove $(OUT)/"
	@echo "  make clean-cache    Drop the Docker build cache (forces a full rebuild)"
	@echo
	@echo "  TARGET=$(TARGET)  DPU=$(DPU)"

build:
	@mkdir -p $(OUT)
	@$(BUILD) --target artifact --build-arg TARGET=$(TARGET) \
	    --output type=local,dest=$(OUT) . > $(OUT)/build.log 2>&1 || \
	    { echo "BUILD FAILED -- last 30 lines:"; $(STRIP) < $(OUT)/build.log | tail -30; exit 1; }
	@$(STRIP) < $(OUT)/build.log | grep -E "==>|static:|ELF|^(warning|error)" \
	    || echo "(sources unchanged -- reused the cached build)"
	@chmod 0755 $(BIN)
	@ls -l $(BIN)

test:
	@$(BUILD) --no-cache-filter test --target test . 2>&1 \
	    | $(STRIP) | grep -E "^(test|running|error|warning)|test result|panicked"

# What CI will do, in the same order, using the same scripts.
check: test
	@mkdir -p $(OUT)
	@for t in $(TARGETS); do \
	    printf '==> %s ... ' "$$t"; \
	    if $(BUILD) --no-cache-filter build --target build --build-arg TARGET=$$t . \
	         > $(OUT)/check-$$t.log 2>&1; then \
	        $(STRIP) < $(OUT)/check-$$t.log | grep -m1 "static:"; \
	    else \
	        echo "FAILED"; \
	        echo "--- last 30 lines of $(OUT)/check-$$t.log ---"; \
	        $(STRIP) < $(OUT)/check-$$t.log | tail -30; \
	        exit 1; \
	    fi; \
	done
	@echo
	@echo "check: tests pass, both targets build static"

# Only the copy touches the network; the build stays in Docker.
deploy: build
	scp $(BIN) $(DPU):/usr/local/sbin/bf2-storage

shell:
	$(DOCKER) run --rm -it -v $(CURDIR):/src -w /src rust:slim bash

clean:
	rm -rf $(OUT)

clean-cache:
	$(DOCKER) buildx prune --filter type=exec.cachemount --force
