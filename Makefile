KDIR ?= /lib/modules/$(shell uname -r)/build
LLVM ?= 1
KERNEL_RUSTC ?= $(or $(RUSTC),rustc)
CARGO ?= cargo

.PHONY: all module tools test vm-test vm-powercut vm-writeback-fault check clean
all: tools module

tools:
	$(CARGO) build --release

module:
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" LLVM="$(LLVM)" RUSTC="$(KERNEL_RUSTC)" modules

test:
	$(CARGO) test

vm-test: tools module
	./tests/run-vm.sh

vm-powercut: tools module
	VM_LOG="$${VM_LOG:-build/vm-powercut.log}" ./tests/run-vm.sh --power-cut

vm-writeback-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-writeback-fault.log}" ./tests/run-vm.sh --writeback-fault

check: test vm-test

clean:
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" clean
	$(CARGO) clean
