# Building the kernel layer

Both halves compile. This is the exact recipe, verified end to end on Ubuntu
24.04, including inside a container whose *running* kernel is not the target.

## What you need

```bash
apt-get install -y linux-headers-generic linux-tools-generic libbpf-dev clang
```

That is all. No hardware, no matching kernel, no special privileges beyond
installing packages.

## The module

```bash
cd omnia-kmod
make -C /lib/modules/$(uname -r)/build M=$PWD modules
```

Produces `omnia_kmod.ko`. Builds warning-clean.

**You do not need to be running the kernel you build for.** The module builds
against Ubuntu 24.04's 6.8 kernel and its newer HWE kernel (7.0, which the
image runs), and `linux-headers-generic` installs the 6.8 headers on
any machine. Building against them proves the C is correct against the real
kernel API; *loading* it is the separate step that needs a matching machine.

To build against a specific kernel rather than the running one:

```bash
make -C /lib/modules/6.8.0-139-generic/build M=$PWD modules
```

In production this is DKMS's job — see `dkms.conf`. DKMS rebuilds the module on
the user's machine against whatever kernel they are actually running, which is
why the ABI parity test in `runtime/crates/omnia-abi` exists: that rebuild and
the userspace package are compiled months apart.

## The BPF objects

```bash
cd bpf
make
```

`vmlinux.h` is generated first, from the build host's BTF:

```bash
bpftool btf dump file /sys/kernel/btf/vmlinux format c > vmlinux.h
```

The resulting objects are still portable. CO-RE relocations resolve against the
*running* kernel's BTF at load time, so an object built here loads on a Pi.

### If bpftool says it cannot find itself

`/usr/sbin/bpftool` is a wrapper that dispatches to a build matching the
*running* kernel. On a machine running something other than an Ubuntu kernel —
a container on a custom hypervisor kernel, say — that lookup fails. Call the
real binary:

```bash
/usr/lib/linux-tools/6.8.0-139-generic/bpftool btf dump file \
    /sys/kernel/btf/vmlinux format c > vmlinux.h
```

`/sys/kernel/btf/vmlinux` is the *running* kernel's BTF and is what you want
regardless: it describes the kernel whose structures the programs will read.

## What compiling does and does not prove

| Proven by compiling | Proven by booting | Not proven yet |
|---|---|---|
| The C is valid against a real kernel API | The module loads into Ubuntu's 6.8 kernel and creates `/dev/omnia` | The guard holds on hardware that is not a live image: an installed disk, LVM, LUKS |
| Every struct and tracepoint the BPF reads exists in BTF | All 16 guard programs pass the verifier and attach to their LSM hooks | The watchdog firing on a hung executor |
| The LSM hooks and tracepoints are well-formed sections | All 4 probes attach; the guard, filled and reported active, refuses `omnia.slice` writes to sudoers, the ledger, its own pins and the boot medium, and the daemon holds the executor claim | Any of it survives a reboot |
| `omnia_abi.h` agrees with the Rust side | Objects built against one kernel's BTF (6.18) load on another (6.8): CO-RE works | |

The middle column comes from `tests/iso-boot/run.sh`, which boots the live ISO in
QEMU and runs `omnia-selftest` inside it; see `images/BUILDING.md`. No hardware
was needed for any of it.

The guard is proven to guard: the self-test runs commands inside
`omnia.slice` and watches them be refused, and runs the same ones outside it
and watches them succeed. Its `guard_attaches` check still loads a second,
empty copy of the guard and detaches it again. That is safe for the reason
the first version of this paragraph gave: with empty maps every hook allows
everything.

A third bug survived that first compile, and it's a warning about what
"compiles" is worth. The Makefile's link step ran `bpftool gen object $@ $@`,
which truncates the object to zero bytes before reading it, and hid the error
behind `2>/dev/null || true`. `clang` succeeded, `make` succeeded, and every
object it produced was empty. Nothing noticed until the packaged objects failed
to load on a booted image ("not a proper ELF object"). The link now writes to a
separate file and failures stop the build, and `packaging/build-debs.sh` refuses
anything that isn't an ELF object.

Two bugs were caught the first time this was actually compiled, both invisible
to inspection:

- `kfifo_out` is `__must_check`, and the eviction path discarded its result. A
  short dequeue would have left the ring in a state the following `kfifo_in`
  papered over, attributing the failure to the new event rather than to the
  eviction.
- `omnia_probes.bpf.c` used `struct trace_event_raw_block_rq_error`, which does
  not exist. `block_rq_error` is a `DEFINE_EVENT` on the `block_rq_completion`
  class, so the kernel generates the struct under the *class* name. The name
  that looks right compiles only until it meets a real `vmlinux.h`.
