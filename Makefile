NAME := shuttle
PACKAGE_NAME := github.com/cyejing/shuttle
VERSION := `git describe --dirty`
COMMIT := `git rev-parse HEAD`


build: 
	cargo build --verbose --release

test:
	cargo test --verbose

clean:
	cargo clean

check: 
	cargo check
	cargo fmt --check -v
	cargo clippy -- -D warnings

fix:
	cargo clippy --all --fix --allow-dirty --allow-staged
	cargo fmt

# ---------------------------------------------------------------------------
# Versions and releases, see release.sh.
#
#   make dev              start the next version, depend on sibling checkouts
#   make dev LEVEL=minor  same, bumping minor (or major)
#   make patch            depend on sibling checkouts, keep the version
#   make unpatch          depend on published versions, no commit
#   make push             depend on published versions, commit, git push
#   make release          release commit + tag v<version>, git push (CI builds binaries)
#   make status           version and where dependencies come from
#
# YES=1 skips confirmations, DRY_RUN=1 does a dry run.
LEVEL ?=

.PHONY: build clean check test fix dev patch unpatch publish push release status

dev:
	./release.sh dev $(LEVEL)

patch unpatch publish push release status:
	./release.sh $@
