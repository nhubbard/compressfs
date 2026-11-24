KDIR ?= /lib/modules/$(shell uname -r)/build
LLVM ?= 1
KERNEL_RUSTC ?= $(or $(RUSTC),rustc)
CARGO ?= cargo

.PHONY: all module tools test vm-test vm-powercut vm-writeback-fault vm-io-trace vm-write-io-trace vm-read-fault vm-payload-write-fault check clean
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

vm-io-trace: tools module
	VM_LOG="$${VM_LOG:-build/vm-io-trace.log}" ./tests/run-vm.sh --io-trace

vm-read-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-read-fault.log}" ./tests/run-vm.sh --read-fault

vm-write-io-trace: tools module
	VM_LOG="$${VM_LOG:-build/vm-write-io-trace.log}" ./tests/run-vm.sh --write-io-trace

vm-payload-write-fault: tools module
	VM_LOG="$${VM_LOG:-build/vm-payload-write-fault.log}" ./tests/run-vm.sh --payload-write-fault

check: test vm-test

clean:
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" clean
	$(CARGO) clean
