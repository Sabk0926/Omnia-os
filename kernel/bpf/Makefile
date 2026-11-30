# BPF CO-RE build. Produces two objects plus the vmlinux.h they compile against.
#
# CO-RE means these objects are built once and load on any kernel new enough to
# have the hooks -- which matters here because the same .deb must work on an
# Ubuntu desktop kernel, a Raspberry Pi kernel and a vendor BSP kernel.

CLANG   ?= clang
BPFTOOL ?= bpftool
ARCH    := $(shell uname -m | sed 's/x86_64/x86/;s/aarch64/arm64/;s/armv7l/arm/')

OBJS := omnia_probes.bpf.o omnia_guard.bpf.o

CFLAGS := -g -O2 -target bpf -D__TARGET_ARCH_$(ARCH) \
          -Wall -Werror -Wno-unused-function -I.

all: vmlinux.h $(OBJS)

# Generated from the BUILD host's kernel BTF. The resulting objects are still
# portable: CO-RE relocations are resolved against the RUNNING kernel's BTF at
# load time, not against this file.
#
# Wrapped in a pragma that silences one warning for this file alone. Kernel
# 7.0's BTF dumps bare forward declarations inside struct bodies
# (`struct aes_enckey;`), which clang reports as declaring nothing, and -Werror
# made that fatal: CI's runner moved to 7.0 and every BPF build broke. Our own
# code keeps every warning. One line per step, so a failed dump still stops
# the build instead of hiding behind the last echo.
vmlinux.h:
	echo '#pragma clang diagnostic push' > $@.tmp
	echo '#pragma clang diagnostic ignored "-Wmissing-declarations"' >> $@.tmp
	$(BPFTOOL) btf dump file /sys/kernel/btf/vmlinux format c >> $@.tmp
	echo '#pragma clang diagnostic pop' >> $@.tmp
	mv $@.tmp $@

# Compile, then link through bpftool, which finalises the object the way libbpf
# expects. The link writes to a separate file: `gen object $@ $@` opens its
# output for writing before reading its input, truncating the object to zero
# bytes. That line used to end in `2>/dev/null || true`, so every object this
# Makefile produced was empty and nothing said so until one failed to load on a
# booted image. Errors now stop the build.
%.bpf.o: %.bpf.c omnia_bpf.h vmlinux.h
	$(CLANG) $(CFLAGS) -c $< -o $@.unlinked
	$(BPFTOOL) gen object $@ $@.unlinked
	rm -f $@.unlinked
	@test -s $@ || { echo "$@ is empty" >&2; exit 1; }

verify: $(OBJS)
	@for obj in $(OBJS); do \
		echo "== $$obj"; \
		$(BPFTOOL) prog load $$obj /sys/fs/bpf/omnia-verify-test 2>&1 | head -20; \
		rm -f /sys/fs/bpf/omnia-verify-test; \
	done

clean:
	rm -f $(OBJS) vmlinux.h vmlinux.h.tmp

.PHONY: all verify clean
