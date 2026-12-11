KDIR ?= /lib/modules/$(shell uname -r)/build
# Match the C toolchain used by the selected kernel build.
LLVM ?= $(if $(shell sed -n '/^CONFIG_CC_IS_GCC=y$$/p' "$(KDIR)/.config" 2>/dev/null),,1)
KERNEL_RUSTC ?= $(or $(RUSTC),$(wildcard $(CURDIR)/build/deps/tools/rustc),rustc)
CARGO ?= cargo
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
SBINDIR ?= $(PREFIX)/sbin
REQUIRE_MODULE_SIGNATURE ?= 0
export TMPDIR ?= $(CURDIR)/build/scratch

KERNEL_MODULE_DIR := $(abspath $(KDIR)/..)
NVME_MODULE_DIR := $(KERNEL_MODULE_DIR)/kernel/drivers/nvme
KERNEL_NVME_MODULES := $(NVME_MODULE_DIR)/common/nvme-keyring.ko.zst:$(NVME_MODULE_DIR)/common/nvme-auth.ko.zst:$(NVME_MODULE_DIR)/host/nvme-core.ko.zst:$(NVME_MODULE_DIR)/host/nvme.ko.zst

export KERNEL_IMAGE ?= $(wildcard $(KERNEL_MODULE_DIR)/vmlinuz)
LOOP_MODULE_PATH := $(KERNEL_MODULE_DIR)/kernel/drivers/block/loop.ko
export LOOP_MODULE ?= $(firstword $(wildcard $(LOOP_MODULE_PATH) $(addprefix $(LOOP_MODULE_PATH).,zst xz gz)))
export QEMU ?= $(or $(wildcard $(CURDIR)/build/deps/qemu/qemu),qemu-system-x86_64)
export GUEST_CC ?= $(or $(wildcard $(CURDIR)/build/deps/guest/cc),cc)
ifeq ($(words $(wildcard $(subst :, ,$(KERNEL_NVME_MODULES)))),4)
export NVME_MODULES ?= $(KERNEL_NVME_MODULES)
endif

.PHONY: all module tools install-tools test vm-test vm-powercut vm-writeback-fault vm-io-trace vm-write-io-trace vm-read-fault vm-checkpoint-read-fault vm-paged-checkpoint-read-fault vm-payload-write-fault vm-punch-fault vm-reclaim-fault check clean
all: tools module

tools module test clean: | build/scratch

build/scratch:
	mkdir -p "$@"

tools:
	$(CARGO) build --release

install-tools: tools
	install -Dm755 "$${CARGO_TARGET_DIR:-target}/release/compressfs-import" "$(DESTDIR)$(BINDIR)/compressfs-import"
	install -Dm755 "$${CARGO_TARGET_DIR:-target}/release/mkcompressfs" "$(DESTDIR)$(BINDIR)/mkcompressfs"
	install -Dm755 "$${CARGO_TARGET_DIR:-target}/release/cfsstat" "$(DESTDIR)$(BINDIR)/cfsstat"
	install -Dm755 "$${CARGO_TARGET_DIR:-target}/release/mkfs-compressfs" "$(DESTDIR)$(SBINDIR)/mkfs.compressfs"
	install -Dm755 "$${CARGO_TARGET_DIR:-target}/release/fsck-compressfs" "$(DESTDIR)$(SBINDIR)/fsck.compressfs"

module:
	@test -f "$(KDIR)/Makefile" || { \
		printf 'Kernel build tree missing at %s. Set KDIR to a prepared matching kernel build tree.\n' "$(KDIR)" >&2; \
		exit 2; \
	}
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" LLVM="$(LLVM)" RUSTC="$(KERNEL_RUSTC)" modules

.PHONY: install install-module
install: install-tools install-module

install-module: module
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" LLVM="$(LLVM)" RUSTC="$(KERNEL_RUSTC)" \
		INSTALL_MOD_PATH="$(if $(DESTDIR),$(abspath $(DESTDIR)))" INSTALL_MOD_DIR=updates/compressfs \
		$(if $(DESTDIR),DEPMOD=true) modules_install

.PHONY: check-install
check-install:
	@mkdir -p "$(CURDIR)/build"
	@set -eu; \
		work=$$(mktemp -d "$(CURDIR)/build/install-check.XXXXXXXX"); \
		trap 'rm -rf -- "$$work"' EXIT; \
		$(MAKE) install "DESTDIR=$$work/stage" PREFIX=/usr BINDIR=/usr/bin SBINDIR=/usr/sbin; \
		release=$$($(MAKE) -s --no-print-directory -C "$(KDIR)" kernelrelease); \
		set -- "$$work"/stage/lib/modules/"$$release"/updates/compressfs/compressfs.ko*; \
		test "$$#" -eq 1; \
		test -f "$$1"; \
		test "$$(modinfo -F alias "$$1")" = fs-compressfs; \
		module_dir="$$work/stage/lib/modules/$$release"; \
		touch "$$module_dir/modules.order" "$$module_dir/modules.builtin" "$$module_dir/modules.builtin.modinfo"; \
		depmod -b "$$work/stage" "$$release"; \
		test "$$(modprobe -C /dev/null -d "$$work/stage" -S "$$release" --resolve-alias fs-compressfs)" = compressfs; \
		vermagic=$$(modinfo -F vermagic "$$1"); \
		test "$${vermagic%% *}" = "$$release"; \
	signer=$$(modinfo -F signer "$$1"); \
	if [ -n "$$signer" ]; then \
		printf 'Staged module signer: %s\n' "$$signer"; \
	elif [ "$(REQUIRE_MODULE_SIGNATURE)" = 1 ]; then \
		printf 'Staged module has no signature for %s\n' "$$release" >&2; exit 1; \
	else \
		printf 'Staged module is unsigned for %s\n' "$$release"; \
	fi; \
		test -x "$$work/stage/usr/sbin/mkfs.compressfs"; \
		"$$work/stage/usr/sbin/mkfs.compressfs" --help | rg -F -- '--attribute-format'; \
		mkdir "$$work/input"; \
		printf 'staged installation smoke test\n' > "$$work/input/sample"; \
		"$$work/stage/usr/bin/mkcompressfs" --indexed format "$$work/volume.cfs" 65536 \
			829e2b2fcbcd49d7a1dfbd492dfb4320 "$$work/input" --attribute-format; \
		"$$work/stage/usr/sbin/fsck.compressfs" -n "$$work/volume.cfs"; \
		"$$work/stage/usr/bin/mkcompressfs" --indexed verify-checkpoint "$$work/volume.cfs" --previous; \
		"$$work/stage/usr/bin/cfsstat" --record-offline-volume "$$work/history.sqlite" "$$work/volume.cfs"; \
		"$$work/stage/usr/bin/cfsstat" --history "$$work/history.sqlite" > "$$work/history.jsonl"; \
		test -s "$$work/history.jsonl"; \
		printf 'Staged CompressFS installation verified for %s\n' "$$release"

test:
	$(CARGO) test

vm-test: tools module
	./tests/run-vm.sh

vm-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-powercut.log}" ./tests/run-vm.sh --power-cut

vm-writeback-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-writeback-fault.log}" ./tests/run-vm.sh --writeback-fault

.PHONY: vm-flush-fault vm-final-flush-fault vm-sync-final-flush-fault
vm-flush-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-flush-fault.log}" ./tests/run-vm.sh --flush-fault

vm-final-flush-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-final-flush-fault.log}" ./tests/run-vm.sh --final-flush-fault

vm-sync-final-flush-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-sync-final-flush-fault.log}" ./tests/run-vm.sh --sync-final-flush-fault

.PHONY: vm-paged-flush-fault
vm-paged-flush-fault: tools module
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-paged}-preflush-fault.log" ./tests/run-vm.sh --paged-preflush-fault
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-paged}-final-flush-fault.log" ./tests/run-vm.sh --paged-final-flush-fault

.PHONY: vm-paged-batch-fault
vm-paged-batch-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-paged-batch-fault.log}" ./tests/run-vm.sh --paged-batch-fault

.PHONY: vm-paged-truncate-batch-fault
vm-paged-truncate-batch-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-paged-truncate-batch-fault.log}" ./tests/run-vm.sh --paged-truncate-batch-fault

.PHONY: vm-paged-slot-fault
vm-paged-slot-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-paged-slot-fault.log}" ./tests/run-vm.sh --paged-slot-fault

.PHONY: vm-paged-namespace-fault
vm-paged-namespace-fault: tools module
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-paged}-create-final-flush-fault.log" ./tests/run-vm.sh --paged-create-final-flush-fault
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-paged}-rename-final-flush-fault.log" ./tests/run-vm.sh --paged-rename-final-flush-fault

.PHONY: vm-nvme-paged-powercut
vm-nvme-paged-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-paged-powercut.log}" ./tests/run-vm.sh --nvme-paged-power-cut

.PHONY: vm-nvme-paged-unlink-powercut
vm-nvme-paged-unlink-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-paged-unlink-powercut.log}" ./tests/run-vm.sh --nvme-paged-unlink-power-cut

.PHONY: vm-nvme-indexed-mkfs vm-nvme-indexed-mkfs-4kn
vm-nvme-indexed-mkfs: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-mkfs.log}" ./tests/run-vm.sh --nvme-indexed-mkfs

vm-nvme-indexed-mkfs-4kn: tools module
	VM_NVME_LOGICAL_SECTOR=4096 VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-mkfs-4kn.log}" ./tests/run-vm.sh --nvme-indexed-mkfs

.PHONY: vm-nvme-indexed-salvage vm-nvme-indexed-salvage-4kn
vm-nvme-indexed-salvage: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-salvage.log}" ./tests/run-vm.sh --nvme-indexed-salvage

vm-nvme-indexed-salvage-4kn: tools module
	VM_NVME_LOGICAL_SECTOR=4096 VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-salvage-4kn.log}" ./tests/run-vm.sh --nvme-indexed-salvage

.PHONY: vm-nvme-indexed-write-enospc vm-nvme-indexed-write-enospc-4kn
vm-nvme-indexed-write-enospc: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-write-enospc.log}" ./tests/run-vm.sh --nvme-indexed-write-enospc

vm-nvme-indexed-write-enospc-4kn: tools module
	VM_NVME_LOGICAL_SECTOR=4096 VM_INDEXED_ENOSPC_COLD=0 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write-enospc-4kn}-short.log" ./tests/run-vm.sh --nvme-indexed-write-enospc
	VM_NVME_LOGICAL_SECTOR=4096 VM_INDEXED_ENOSPC_COLD=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write-enospc-4kn}-cold.log" ./tests/run-vm.sh --nvme-indexed-write-enospc
	VM_NVME_LOGICAL_SECTOR=4096 VM_INDEXED_ENOSPC_COLD=0 VM_INDEXED_ENOSPC_PRIVATE=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write-enospc-4kn}-private.log" ./tests/run-vm.sh --nvme-indexed-write-enospc

.PHONY: vm-nvme-indexed-wide
vm-nvme-indexed-wide: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-wide.log}" ./tests/run-vm.sh --nvme-indexed-wide

.PHONY: vm-nvme-indexed-scale
vm-nvme-indexed-scale: tools module
	VM_INDEXED_WIDE_EXTENTS=5340577 VM_INDEXED_WIDE_LAYOUT=permuted VM_INDEXED_WIDE_BATCH=1 \
		VM_INDEXED_WIDE_PAYLOAD=compressed-extended VM_NVME_LOGICAL_SECTOR="$${VM_NVME_LOGICAL_SECTOR:-4096}" \
		VM_MEMORY_MIB="$${VM_MEMORY_MIB:-2048}" VM_TIMEOUT="$${VM_TIMEOUT:-360}" \
		VM_LOG="$${VM_LOG:-$${VM_LOG_PREFIX:-build/vm-nvme-indexed}-scale.log}" ./tests/run-vm.sh --nvme-indexed-wide

.PHONY: vm-nvme-indexed-format vm-nvme-indexed-format-4kn
vm-nvme-indexed-format: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-format.log}" ./tests/run-vm.sh --nvme-indexed-format

vm-nvme-indexed-format-4kn: tools module
	VM_NVME_LOGICAL_SECTOR=4096 VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-format-4kn.log}" ./tests/run-vm.sh --nvme-indexed-format

.PHONY: vm-nvme-indexed-qualification
vm-nvme-indexed-qualification: tools module
	for sector in 512 4096; do \
		VM_NVME_LOGICAL_SECTOR=$$sector VM_PARTITION_WORKLOAD=1 VM_PARTITION_NAMESPACE=1 \
			VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-qualification}-$$sector.log" \
			./tests/run-vm.sh --nvme-indexed-mkfs || exit $$?; \
	done

.PHONY: vm-nvme-indexed-trim-fault
vm-nvme-indexed-trim-fault: tools module
	VM_NVME_LOGICAL_SECTOR=512 VM_INDEXED_TRIM_FAULT=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-trim-fault}-512.log" ./tests/run-vm.sh --nvme-indexed-format
	VM_NVME_LOGICAL_SECTOR=4096 VM_INDEXED_TRIM_FAULT=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-trim-fault}-4kn.log" ./tests/run-vm.sh --nvme-indexed-format

.PHONY: vm-nvme-indexed-powercut
vm-nvme-indexed-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-powercut.log}" ./tests/run-vm.sh --nvme-indexed-power-cut

.PHONY: vm-nvme-indexed-punch-powercut
vm-nvme-indexed-punch-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-punch-powercut.log}" ./tests/run-vm.sh --nvme-indexed-punch-power-cut

.PHONY: vm-nvme-indexed-sync-lifecycle
vm-nvme-indexed-sync-lifecycle: tools module
	for sector in 512 4096; do \
		for probe in syncfs freeze fiemap; do \
			delay=$$probe; if [ "$$probe" = syncfs ]; then delay=1; fi; \
			VM_NVME_LOGICAL_SECTOR=$$sector VM_INDEXED_DATA_OP=write VM_INDEXED_SYNC_DELAY=$$delay VM_INDEXED_PUNCH_FAULT= \
				VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-sync-lifecycle}-$$sector-$$probe.log" \
				./tests/run-vm.sh --nvme-indexed-punch-power-cut || exit $$?; \
		done; \
	done

.PHONY: vm-nvme-indexed-punch-flush-fault
vm-nvme-indexed-punch-flush-fault: tools module
	VM_INDEXED_PUNCH_FAULT=preflush VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-punch}-preflush.log" ./tests/run-vm.sh --nvme-indexed-punch-power-cut
	VM_INDEXED_PUNCH_FAULT=final VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-punch}-final.log" ./tests/run-vm.sh --nvme-indexed-punch-power-cut

.PHONY: vm-nvme-indexed-write-flush-fault
vm-nvme-indexed-write-flush-fault: tools module
	VM_NVME_LOGICAL_SECTOR=512 VM_INDEXED_DATA_OP=write VM_INDEXED_PUNCH_FAULT=preflush VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write}-preflush.log" ./tests/run-vm.sh --nvme-indexed-punch-power-cut
	VM_NVME_LOGICAL_SECTOR=512 VM_INDEXED_DATA_OP=write VM_INDEXED_PUNCH_FAULT=final VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write}-final.log" ./tests/run-vm.sh --nvme-indexed-punch-power-cut
	VM_NVME_LOGICAL_SECTOR=4096 VM_INDEXED_DATA_OP=write VM_INDEXED_PUNCH_FAULT=preflush VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write}-4kn-preflush.log" ./tests/run-vm.sh --nvme-indexed-punch-power-cut
	VM_NVME_LOGICAL_SECTOR=4096 VM_INDEXED_DATA_OP=write VM_INDEXED_PUNCH_FAULT=final VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-write}-4kn-final.log" ./tests/run-vm.sh --nvme-indexed-punch-power-cut

.PHONY: vm-nvme-indexed-symlink-powercut
vm-nvme-indexed-symlink-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-symlink-powercut.log}" ./tests/run-vm.sh --nvme-indexed-symlink-power-cut

.PHONY: vm-nvme-indexed-tmpfile-powercut
vm-nvme-indexed-tmpfile-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-tmpfile-powercut.log}" ./tests/run-vm.sh --nvme-indexed-tmpfile-power-cut

.PHONY: vm-nvme-indexed-unlink-powercut
vm-nvme-indexed-unlink-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-unlink-powercut.log}" ./tests/run-vm.sh --nvme-indexed-unlink-power-cut

.PHONY: vm-nvme-indexed-namespace-powercut-4kn
vm-nvme-indexed-namespace-powercut-4kn: tools module
	for probe in unlink tmpfile symlink; do \
		VM_NVME_LOGICAL_SECTOR=4096 \
			VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-namespace-powercut}-4kn-$$probe.log" \
			./tests/run-vm.sh --nvme-indexed-$$probe-power-cut || exit $$?; \
	done

.PHONY: vm-nvme-paged-flush-fault
vm-nvme-paged-flush-fault: tools module
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-paged}-preflush-fault.log" ./tests/run-vm.sh --nvme-paged-preflush-fault
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-paged}-final-flush-fault.log" ./tests/run-vm.sh --nvme-paged-final-flush-fault

vm-io-trace: tools module
	VM_LOG="$${VM_LOG:-build/vm-io-trace.log}" ./tests/run-vm.sh --io-trace

vm-read-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-read-fault.log}" ./tests/run-vm.sh --read-fault

vm-checkpoint-read-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-checkpoint-read-fault.log}" ./tests/run-vm.sh --checkpoint-read-fault

vm-paged-checkpoint-read-fault: override export GUEST_FSCK := 1
vm-paged-checkpoint-read-fault: tools module
	VM_PAGED_FAULT_SLOT=0 VM_LOG="$${VM_LOG_PREFIX:-build/vm-paged-checkpoint-read-fault}-0.log" ./tests/run-vm.sh --paged-checkpoint-read-fault
	VM_PAGED_FAULT_SLOT=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-paged-checkpoint-read-fault}-1.log" ./tests/run-vm.sh --paged-checkpoint-read-fault

.PHONY: vm-indexed-attributes
vm-indexed-attributes: tools module
	VM_ATTRIBUTE_FAULT=none VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-attributes}.log" ./tests/run-vm.sh --indexed-attributes
	VM_ATTRIBUTE_FAULT=preflush VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-attributes}-preflush.log" ./tests/run-vm.sh --indexed-attributes
	VM_ATTRIBUTE_FAULT=final VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-attributes}-final.log" ./tests/run-vm.sh --indexed-attributes
	VM_ATTRIBUTE_FAULT=cut VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-attributes}-cut.log" ./tests/run-vm.sh --indexed-attributes

.PHONY: vm-indexed-attribute-tools
vm-indexed-attribute-tools: tools module
	VM_ATTRIBUTE_FAULT=none VM_ATTRIBUTE_TOOLS=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-attribute-tools}.log" ./tests/run-vm.sh --indexed-attributes

.PHONY: vm-nvme-indexed-attribute-tools-4kn
vm-nvme-indexed-attribute-tools-4kn: tools module
	VM_NVME_LOGICAL_SECTOR=4096 VM_ATTRIBUTE_FAULT=none VM_ATTRIBUTE_TOOLS=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-attribute-tools-4kn}.log" ./tests/run-vm.sh --nvme-indexed-attributes

.PHONY: vm-nvme-indexed-attribute-powercut-4kn
vm-nvme-indexed-attribute-powercut-4kn: tools module
	for probe in cut acl-cut; do \
		VM_NVME_LOGICAL_SECTOR=4096 VM_ATTRIBUTE_FAULT=$$probe \
			VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed-attribute-powercut-4kn}-$$probe.log" \
			./tests/run-vm.sh --nvme-indexed-attributes || exit $$?; \
	done

.PHONY: vm-indexed-acl-recovery
vm-indexed-acl-recovery: tools module
	VM_ATTRIBUTE_FAULT=acl-preflush VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-acl}-preflush.log" ./tests/run-vm.sh --indexed-attributes
	VM_ATTRIBUTE_FAULT=acl-final VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-acl}-final.log" ./tests/run-vm.sh --indexed-attributes
	VM_ATTRIBUTE_FAULT=acl-cut VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-acl}-cut.log" ./tests/run-vm.sh --indexed-attributes

.PHONY: vm-indexed-checkpoint-read-fault
vm-indexed-checkpoint-read-fault: tools module
	VM_INDEXED_FAULT_SLOT=0 VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-0.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=1 VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-1.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=payload VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-payload.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=inode VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-inode.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=extent VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-extent.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=directory VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-directory.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=payload-overwrite VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-payload-overwrite.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=payload-punch VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-payload-punch.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault
	VM_INDEXED_FAULT_SLOT=payload-truncate VM_LOG="$${VM_LOG_PREFIX:-build/vm-indexed-checkpoint-read-fault}-payload-truncate.log" ./tests/run-vm.sh --indexed-checkpoint-read-fault

.PHONY: vm-paged-older-root-read-fault
vm-paged-older-root-read-fault: override export GUEST_FSCK := 1
vm-paged-older-root-read-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-paged-older-root-read-fault.log}" ./tests/run-vm.sh --paged-older-root-read-fault

vm-write-io-trace: tools module
	VM_LOG="$${VM_LOG:-build/vm-write-io-trace.log}" ./tests/run-vm.sh --write-io-trace

vm-payload-write-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-payload-write-fault.log}" ./tests/run-vm.sh --payload-write-fault

vm-punch-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-punch-fault.log}" ./tests/run-vm.sh --punch-fault

vm-reclaim-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-reclaim-fault.log}" ./tests/run-vm.sh --reclaim-fault

.PHONY: vm-orphan-recovery-fault
vm-orphan-recovery-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-orphan-recovery-fault.log}" ./tests/run-vm.sh --orphan-recovery-fault

check: test vm-test

# Keep storage probes isolated from each other even under make -j.
.PHONY: check-full
.NOTPARALLEL: check-full
check-full: override export VM_LOG :=
check-full: override export GUEST_FSCK := 1
check-full: test vm-fsck-block vm-powercut vm-writeback-fault vm-flush-fault vm-final-flush-fault vm-sync-final-flush-fault \
	vm-io-trace vm-write-io-trace vm-read-fault vm-checkpoint-read-fault vm-paged-checkpoint-read-fault vm-paged-flush-fault vm-paged-namespace-fault vm-paged-slot-fault vm-paged-batch-fault \
	vm-paged-older-root-read-fault vm-indexed-checkpoint-read-fault vm-paged-truncate-batch-fault vm-payload-write-fault vm-punch-fault vm-reclaim-fault vm-v4-limit \
	vm-orphan-recovery-fault vm-create-fault vm-rename-fault \
	vm-nvme vm-nvme-indexed-mkfs vm-nvme-indexed-mkfs-4kn vm-nvme-indexed-salvage vm-nvme-indexed-salvage-4kn vm-nvme-indexed-wide vm-nvme-indexed-write-enospc vm-nvme-indexed-write-enospc-4kn vm-nvme-indexed-format vm-nvme-indexed-format-4kn vm-nvme-indexed-trim-fault \
	vm-nvme-indexed-powercut vm-nvme-indexed-punch-powercut vm-nvme-indexed-punch-flush-fault vm-nvme-indexed-write-flush-fault vm-nvme-indexed-unlink-powercut vm-nvme-indexed-tmpfile-powercut vm-nvme-indexed-symlink-powercut \
	vm-nvme-paged-powercut vm-nvme-paged-unlink-powercut vm-nvme-paged-flush-fault vm-nvme-concurrent vm-nvme-wide vm-nvme-concurrent-rw vm-nvme-indexed-concurrent-rw vm-nvme-indexed-mixed-truncate vm-nvme-trim vm-nvme-fitrim vm-nvme-paged-fitrim vm-nvme-fitrim-4kn

.PHONY: vm-nvme-indexed-space-pressure
vm-nvme-indexed-space-pressure: tools module
	for sector in 512 4096; do \
		VM_NVME_LOGICAL_SECTOR=$$sector VM_CONCURRENT_RW_FORMAT=indexed \
			VM_INDEXED_SUSTAINED_MIB=256 VM_INDEXED_SUSTAINED_PASSES=3 VM_INDEXED_SUSTAINED_PRESSURE=1 \
			VM_TIMEOUT="$${VM_TIMEOUT:-300}" \
			VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-indexed}-space-pressure-$$sector.log" \
			./tests/run-vm.sh --nvme-concurrent-rw || exit $$?; \
	done

# Keep the longer qualification probes separate from the routine regression matrix.
.PHONY: check-nvme-qualification
.NOTPARALLEL: check-nvme-qualification
check-nvme-qualification: vm-nvme-indexed-qualification vm-nvme-indexed-sync-lifecycle \
	vm-nvme-indexed-namespace-powercut-4kn vm-nvme-indexed-attribute-tools-4kn \
	vm-nvme-indexed-attribute-powercut-4kn vm-nvme-indexed-space-pressure vm-nvme-indexed-scale

clean:
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" clean
	$(CARGO) clean

.PHONY: vm-nvme vm-nvme-concurrent vm-nvme-wide vm-nvme-concurrent-rw vm-nvme-indexed-concurrent-rw vm-nvme-trim vm-nvme-fitrim
vm-nvme: tools module
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-read.log" ./tests/run-vm.sh --nvme-read
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-write.log" ./tests/run-vm.sh --nvme-write
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-powercut.log" ./tests/run-vm.sh --nvme-power-cut
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-flush-fault.log" ./tests/run-vm.sh --nvme-flush-fault
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-final-flush-fault.log" ./tests/run-vm.sh --nvme-final-flush-fault
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-sync-final-flush-fault.log" ./tests/run-vm.sh --nvme-sync-final-flush-fault
	VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme}-v4-final-flush-fault.log" ./tests/run-vm.sh --nvme-v4-final-flush-fault

vm-nvme-concurrent: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-concurrent.log}" ./tests/run-vm.sh --nvme-concurrent

vm-nvme-wide: tools module
	VM_NVME_PAYLOAD=wide VM_VCPUS="$${VM_VCPUS:-4}" VM_LOG="$${VM_LOG:-build/vm-nvme-wide.log}" ./tests/run-vm.sh --nvme-concurrent

vm-nvme-concurrent-rw: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-concurrent-rw.log}" ./tests/run-vm.sh --nvme-concurrent-rw

vm-nvme-indexed-concurrent-rw: tools module
	VM_CONCURRENT_RW_FORMAT=indexed VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-concurrent-rw.log}" ./tests/run-vm.sh --nvme-concurrent-rw

.PHONY: vm-nvme-indexed-mixed-truncate
vm-nvme-indexed-mixed-truncate: tools module
	VM_CONCURRENT_RW_FORMAT=indexed VM_INDEXED_MIXED_TRUNCATE=1 VM_LOG="$${VM_LOG:-build/vm-nvme-indexed-mixed-truncate.log}" ./tests/run-vm.sh --nvme-concurrent-rw

.PHONY: vm-fsck-block
vm-fsck-block: tools module
	GUEST_FSCK=1 VM_LOG="$${VM_LOG:-build/vm-fsck-block.log}" ./tests/run-vm.sh

.PHONY: vm-v4-limit
vm-v4-limit: tools module
	VM_LOG="$${VM_LOG:-build/vm-v4-limit.log}" ./tests/run-vm.sh --v4-limit

.PHONY: vm-create-fault
vm-create-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-create-fault.log}" ./tests/run-vm.sh --create-fault

.PHONY: vm-rename-fault
vm-rename-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-rename-fault.log}" ./tests/run-vm.sh --rename-fault

vm-nvme-trim: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-trim.log}" ./tests/run-vm.sh --nvme-trim


vm-nvme-fitrim: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-fitrim.log}" ./tests/run-vm.sh --nvme-fitrim


.PHONY: vm-nvme-fitrim-4kn
vm-nvme-fitrim-4kn: tools module
	VM_NVME_LOGICAL_SECTOR=4096 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-fitrim-4kn}-fixed.log" ./tests/run-vm.sh --nvme-fitrim
	VM_NVME_LOGICAL_SECTOR=4096 VM_LOG="$${VM_LOG_PREFIX:-build/vm-nvme-fitrim-4kn}-paged.log" ./tests/run-vm.sh --nvme-paged-fitrim

.PHONY: vm-nvme-paged-fitrim
vm-nvme-paged-fitrim: tools module
	VM_LOG="$${VM_LOG:-build/vm-nvme-paged-fitrim.log}" ./tests/run-vm.sh --nvme-paged-fitrim

.PHONY: vm-filesystem-stress
vm-filesystem-stress: tools module
	./tests/run-stress-vm.sh
