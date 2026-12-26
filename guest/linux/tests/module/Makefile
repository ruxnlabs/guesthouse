# Tests of what the guest module has mapped, UVM's memory above all, with a pretend kernel and host, under ASan and UBSan.
BUILD ?= build
MODULE = ../../guest
CFLAGS := -std=gnu17 -O1 -g -Wall -Wextra -Wno-sign-compare -Wno-unused-parameter -fsanitize=address,undefined \
          -fno-sanitize-recover=all -D__KERNEL__
HEADERS := $(addprefix linux/,file fs hrtimer interrupt list mm mman mutex pci poll sched sched/mm \
           semaphore slab string uaccess wait xarray) \
           uapi/asm-generic/mman-common

check: $(BUILD)/test_uvm $(BUILD)/test_mmap
	$(BUILD)/test_uvm
	$(BUILD)/test_mmap

$(BUILD)/test_%: test_%.c kernel.h $(wildcard $(MODULE)/*.c $(MODULE)/*.h) $(BUILD)/headers
	$(CC) $(CFLAGS) -I$(BUILD) -I. -I$(MODULE) -o $@ $<

# Both tests include these, so they are written once, before either is built.
$(BUILD)/headers: Makefile
	@for h in $(HEADERS); do mkdir -p $$(dirname $(BUILD)/$$h) && echo '#include "kernel.h"' > $(BUILD)/$$h.h; done
	@echo '{ 25, 32, 16 }, { 27, 56, 16 }, { 0x30000001, 16, -1 },' > $(BUILD)/uvm_tables.h
	@touch $@

clean:
	rm -rf $(BUILD)

.PHONY: check clean
