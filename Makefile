KDIR ?= /lib/modules/$(shell uname -r)/build
LLVM ?= 1
KERNEL_RUSTC ?= $(or $(RUSTC),rustc)
CARGO ?= cargo

.PHONY: all module tools test vm-test clean
all: tools module

tools:
	$(CARGO) build --release

module:
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" LLVM="$(LLVM)" RUSTC="$(KERNEL_RUSTC)" modules

test:
	$(CARGO) test

vm-test: tools module
	./tests/run-vm.sh

clean:
	$(MAKE) -C "$(KDIR)" M="$(CURDIR)/kernel" clean
	$(CARGO) clean
