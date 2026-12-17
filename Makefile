DOCKER ?= docker
PG_MAJOR ?= 19
IMAGE ?= pg-loro:pg$(PG_MAJOR)
SHARE := /usr/local/share/pg-loro/tests

.PHONY: build artifacts test test-quick interop bench soak fmt lint clean

build:
	$(DOCKER) build --progress=plain --build-arg PG_MAJOR=$(PG_MAJOR) -t $(IMAGE) .

artifacts:
	$(DOCKER) build --target artifacts -o out .

# Full qualification: SQL suites (standalone + preloaded), recovery, concurrency, worker.
test: build
	$(DOCKER) run --rm --network none $(IMAGE) sh $(SHARE)/run_all.sh full

test-quick: build
	$(DOCKER) run --rm --network none $(IMAGE) sh $(SHARE)/run_all.sh quick

# loro-crdt (JS/WASM) <-> pg_loro byte-level interop; needs node on the host.
interop: build
	cd tests && npm ci --ignore-scripts --no-audit --no-fund && DOCKER=$(DOCKER) node interop.cjs $(IMAGE)

bench: build
	$(DOCKER) run --rm --network none $(IMAGE) sh $(SHARE)/run_one.sh $(SHARE)/10_bench.sh

soak: build
	$(DOCKER) run --rm --network none -e SOAK_MINUTES=$${SOAK_MINUTES:-10} $(IMAGE) sh $(SHARE)/run_one.sh $(SHARE)/11_soak.sh

fmt:
	cargo fmt

lint:
	sh tests/check_unsafe.sh
	cargo fmt --check
	cargo clippy --release --locked -- -D warnings

clean:
	cargo clean
