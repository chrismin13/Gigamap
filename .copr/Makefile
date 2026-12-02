# Builds an offline-ready SRPM for Fedora COPR ("Make srpm" build method).
# Usage: make -f .copr/Makefile srpm outdir=<dir>
.PHONY: srpm

SPEC := packaging/rpm/gigamap.spec
VERSION := $(shell awk '/^Version:/ {print $$2; exit}' $(SPEC))
NAME := gigamap
TOPDIR := $(CURDIR)/target/rpmbuild

srpm:
	@command -v rpmbuild >/dev/null || dnf -y install rpm-build
	@command -v cargo >/dev/null || dnf -y install cargo
	@command -v zstd >/dev/null || dnf -y install zstd
	rm -rf "$(TOPDIR)"
	mkdir -p "$(TOPDIR)/SOURCES" "$(TOPDIR)/SRPMS" "$(outdir)"
	git archive --format=tar.gz --prefix="$(NAME)-$(VERSION)/" HEAD \
		-o "$(TOPDIR)/SOURCES/$(NAME)-$(VERSION).tar.gz"
	mkdir -p "$(TOPDIR)/vendor-stage/.cargo"
	cargo vendor --locked "$(TOPDIR)/vendor-stage/vendor" \
		>"$(TOPDIR)/vendor-stage/.cargo/config.toml"
	# Rewrite the absolute vendor path to a relative path inside the unpacked build tree.
	sed -i 's|$(TOPDIR)/vendor-stage/vendor|vendor|g' \
		"$(TOPDIR)/vendor-stage/.cargo/config.toml"
	tar --zstd -cf "$(TOPDIR)/SOURCES/$(NAME)-$(VERSION)-vendor.tar.zst" \
		-C "$(TOPDIR)/vendor-stage" vendor .cargo
	rpmbuild -bs --define "_topdir $(TOPDIR)" "$(SPEC)"
	cp "$(TOPDIR)"/SRPMS/*.src.rpm "$(outdir)/"
