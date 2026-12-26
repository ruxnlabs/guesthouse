# Tests of the guest module's bookkeeping for UVM, with a pretend kernel and host, under ASan and UBSan.
BUILD ?= build
MODULE = ../../guest
CFLAGS := -std=gnu17 -O1 -g -Wall -Wextra -Wno-sign-compare -Wno-unused-parameter -fsanitize=address,undefined \
          -fno-sanitize-recover=all -D__KERNEL__
HEADERS := $(addprefix linux/,file fs hrtimer interrupt list mm mman mutex pci sched sched/mm semaphore slab uaccess wait) \
           uapi/asm-generic/mman-common

check: $(BUILD)/test_uvm
	$(BUILD)/test_uvm

$(BUILD)/test_uvm: test_uvm.c kernel.h $(wildcard $(MODULE)/*.c $(MODULE)/*.h) Makefile
	@for h in $(HEADERS); do mkdir -p $$(dirname $(BUILD)/$$h) && echo '#include "kernel.h"' > $(BUILD)/$$h.h; done
	@echo '{ 25, 32, 16 }, { 27, 56, 16 }, { 0x30000001, 16, -1 },' > $(BUILD)/uvm_tables.h
	$(CC) $(CFLAGS) -I$(BUILD) -I. -I$(MODULE) -o $@ test_uvm.c

clean:
	rm -rf $(BUILD)

.PHONY: check clean
