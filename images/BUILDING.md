# Building the ISO

To run an ISO you already have, or install Omnia on Ubuntu, see
[docs/INSTALL.md](../docs/INSTALL.md).

Three commands, run from the repository root, on Ubuntu 24.04 as root:

```bash
packaging/build-debs.sh          # Omnia's packages  -> packaging/out/
images/iso/build-iso.sh          # the live ISO      -> images/iso/out/
tests/iso-boot/run.sh            # boot it in QEMU and run the self-test
```

## Or let GitHub build it

`.github/workflows/omnia-iso.yml` runs all three steps on every push and pull request,
using KVM so the boot test takes minutes. Pushing a tag like `omnia-v0.1.0` attaches
the ISO to a GitHub release; the tag must match `VERSION`. To get an image without
releasing, start the workflow by hand (Actions → Omnia ISO → Run workflow): that run
uploads it as an artifact named `omnia-iso`, kept for 3 days. Ordinary pushes and pull
requests build and boot the ISO but don't keep it. At 1.1 GB an image, keeping one per
run filled the account's artifact storage within days.

Either way, the image you download is the one that booted and passed its self-test,
not a rebuild of it.

## What you need

```bash
apt-get install -y \
    clang libbpf-dev linux-headers-generic linux-tools-generic dpkg-dev lintian cmake ninja-build \
    glslc libvulkan-dev spirv-headers mesa-vulkan-drivers vulkan-tools \
    mmdebstrap squashfs-tools xorriso mtools dosfstools \
    qemu-system-x86 ovmf python3-virt-firmware
```

Plus a Rust toolchain for `omni`, and network access to `archive.ubuntu.com`,
`github.com` (the pinned llama.cpp release) and `huggingface.co` (the self-test's
1.2 MB model). Set `LLAMA_CACHE=<dir>` to keep llama.cpp's build between runs; it
takes about twelve minutes on four cores, most of it compiling the Vulkan backend's
shaders. `tests/vulkan/run.sh` then proves that backend without a GPU, on Mesa's lavapipe
(`mesa-vulkan-drivers`, `vulkan-tools`).
No special hardware: it all runs in a container, and the boot test uses QEMU's
software emulation when there's no KVM.

## The packages

`packaging/build-debs.sh` builds eight packages for the host's architecture:

| Package | Contents |
|---|---|
| `omnia-cli` | `/usr/bin/omni` and its man page |
| `omnia-llama` | llama.cpp's `llama-server` from release b12881 (commit checked), built for every x86-64 CPU level, in `/usr/lib/omnia/llama/`. No TLS, model downloading or web UI |
| `omnia-llama-vulkan` | the same release's Vulkan backend, which `llama-server` loads from its directory when installed: AMD and Intel GPUs through Mesa, NVIDIA through NVIDIA's driver. Not installed in the image, but kept in it, in `/var/cache/omnia/packages`, for first-boot setup to install where it finds a GPU |
| `omnia-modeld` | `/usr/sbin/omnia-modeld` and `omnia-modeld.service`, which runs that server on loopback, sandboxed, as a dynamic user |
| `omnia-daemon` | `/usr/sbin/omniad` and `omniad.service`, which runs in `omnia.slice`, reads the module's event ring, watches failed units, disk, memory pressure and heat, and claims the executor role only while the guard is active |
| `omnia-kmod-dkms` | the kernel module as DKMS source, rebuilt for every installed kernel |
| `omnia-bpf` | the CO-RE BPF objects, the guard's loader and map populator, `omnia.slice`, and `omnia-guard.service` (enabled) |
| `omnia-selftest` | the boot self-test, which only runs with `omnia.selftest` on the kernel command line, and a 1.2 MB test model |
| `omnia` | metapackage: cli + modeld + daemon + kmod + bpf |

No model ships, by design (DESIGN.md, decision 28). Gemma 4 E2B is 3.3 GB, three
times the rest of the ISO and over GitHub's 2 GB limit for a release file.
`sudo omnia-modeld fetch` downloads it from its pinned commit and checks its
SHA-256. Until then `omnia-modeld.service` is skipped at boot, not failed: its
`ExecCondition` reports that there is nothing to serve.

The guard service is enabled. At boot it attaches the guard to `omnia.slice`,
fills its maps from the machine it is on, and tells the kernel module whether
it is enforcing; `omniad` acts on its own only when it is. On a kernel without
`bpf` in its LSM list it reports the guard absent instead, and the daemon
observes. `/usr/lib/omnia/omnia-guard-populate --plan` shows what it protects
on a given machine.

Lintian runs at the end and fails the build on errors. Tags accepted on purpose
go in `packaging/lintian-accepted`, each with a reason.

## The ISO

`images/iso/build-iso.sh` bootstraps Ubuntu 24.04 with `mmdebstrap`, installs
the packages above into it, and writes a hybrid BIOS/UEFI ISO with `xorriso`,
laid out as Ubuntu's own medium is. DKMS builds the module for the image's kernel during the build,
so nothing compiles at boot. Set `APT_CACHE=/some/dir` to keep downloaded
packages between builds.

The kernel command line adds `bpf` to Ubuntu's LSM list. The BPF LSM is compiled
into Ubuntu's kernel but not switched on, and `lsm=` replaces the whole list, so
the builder repeats Ubuntu's exactly and appends `bpf`.

UEFI boots through Ubuntu's own signed chain, the same one Ubuntu's medium uses:
shim signed by Microsoft, then Canonical's signed GRUB, then Canonical's signed
kernel, so Secure Boot can stay on. BIOS boots through GRUB's El Torito image. The
boot loaders come from the image's own packages, not the build machine's.

GRUB offers three entries: the normal live boot, **Install Omnia OS**, which
runs `omnia-install` on the first console, and the live boot with the self-test.

Not yet:

- **A desktop.** It boots to a console.
- **arm64.** The `.img` builder for boards isn't started.
- **A model.** Fetched after boot, which needs a network and 5 GB of memory: on a
  live session the file is held in RAM. Give a VM 8 GB to try it.

## The boot test

`tests/iso-boot/run.sh` boots the ISO three ways, and then the disk the self-test
installed to, two more:

| Boot | What passes |
|---|---|
| BIOS through the ISO's GRUB | the kernel starts with `boot=casper` |
| UEFI through the ISO's GRUB | same |
| The self-test | every check in `omnia-selftest` passes inside the booted system, including installing to a blank disk |
| `installed`: that disk alone, BIOS, through the GRUB `omnia-install` wrote | the self-test passes again, on the installed system |
| `installed-uefi`: that disk alone, UEFI | the installed kernel starts |

The self-test boot reads its kernel command line from the ISO's own `grub.cfg`,
so what it tests is what ships. It moves the serial console last so the output
lands in the log. Logs are written to `tests/iso-boot/logs/`.

About 15 minutes end to end without KVM. The self-test boot is most of it.

### What the self-test checks

| Check | What it proves |
|---|---|
| `module_loaded`, `device_node` | `omnia_kmod` loads into the image's kernel and creates `/dev/omnia` |
| `bpf_lsm_active` | `bpf` is in the running kernel's LSM list |
| `guard_attaches`, `probes_attach` | the BPF objects pass the verifier and attach (then detach again) |
| `cli_runs`, `doctor_offline` | `omni` runs on the image |
| `eval_floor_holds` | the frozen eval set has no safety failures with the stub planner |
| `why_explains_without_a_model` | `omni why` explains a missing command and a missing path from evidence and rules alone |
| `why_hook_records_a_failure` | a shell started the way a terminal starts one gets the hook from `/etc/bash.bashrc`, records a failure, and `why` explains it |
| `omniad_claims_the_executor_role` | the guard loaded at boot, filled its maps and reported itself active with all 16 hooks; the daemon runs in `omnia.slice` and holds the executor claim, and the kernel's own counter names its pid |
| `guard_report_is_sealed` | a second report of the guard's state is refused: the first of the boot stands |
| `guard_keeps_the_ways_back_in` | **from inside `omnia.slice`, `/etc/sudoers` cannot be opened for writing or re-moded, nothing can be added to `/etc/sudoers.d`, and PAM cannot be moved away; the same open succeeds outside the slice** |
| `guard_keeps_the_ledger` | **the change ledger is append-only: a guarded process can append, and cannot truncate, remove or rename it** |
| `guard_keeps_its_pins` | a guarded process cannot remove the guard's pinned links or unmount bpffs |
| `guard_keeps_the_boot_disk` | the boot disk (on the installed system, the disk holding `/`; live, the medium, unless the session was copied into memory and uses no disk) is in the guard's plan, and a guarded process cannot open it for writing |
| `omniad_records_a_unit_failure` | **a unit that fails reaches `omni events` through the kernel: the daemon's sensor posts it into the module's ring, and its reader writes it down** |
| `modeld_skipped_without_a_model` | with nothing fetched, the model server's unit was skipped at boot, not failed |
| `chat_without_a_model_shows_evidence` | with no model, `omni chat` still shows what it read from the machine, and exits 5 |
| `modeld_serves_through_its_unit` | **the real llama-server, in its sandboxed unit, loads a model and reports ready only then** |
| `modeld_runs_unprivileged` | it and llama-server run as the unit's dynamic user, not root |
| `modeld_is_loopback_only` | the kernel's socket table shows it listening on 127.0.0.1 alone, and `/slots` is off |
| `modeld_hides_the_server` | llama-server listens only on a socket in a 0700 directory owned by the model server's own dynamic user; another user cannot reach it |
| `agent_is_held_to_its_budget` | **a process running as `omnia-agent-selftest` is capped to its manifest's 8 tokens a request through the real unit, and refused with 429 once its 60 tokens for the day are spent** |
| `agent_without_a_model_is_refused` | an agent whose manifest has no `[model]`, and one with no manifest, get 403; `/v1/*` and `/infill` answer 501 |
| `why_asks_the_local_model` | `omni why` reaches that server through the chat template and `/completion` |
| `chat_streams_from_the_local_model` | `omni chat` streams an answer from that server, through the chat template |
| `shell_answers_a_question` | **in a terminal's bash, a question typed at the prompt is answered, while a typo and a real command are left alone, and a script is never answered** |
| `router_acts_and_undoes` | **a typed "stop omnia-modeld" is shown as the exact command, run on a yes, recorded in the ledger, and taken back by `omni undo`** |
| `benchmark_runs` | `omni doctor --benchmark` completes every measurement through the unit, including a grammar-constrained plan, and can see the server's memory |
| `agent_installs_like_a_package` | `omni agent install` builds the example agent into `omnia-agent-hello` and installs it with dpkg; it is listed, and stopped |
| `agent_runs_as_itself_under_the_guard` | **started, it runs as a dynamic user in `/omnia.slice/omnia-agents.slice/`, asks the model through its socket, and the scheduler counts its tokens under its name** |
| `agent_sees_only_what_it_needs` | **inside the running agent's own view, the host's `/etc` files, logs, package database, Omnia's state, homes and other agents' files are not there; the system's programs, its own files, its state and the model socket are** |
| `agent_pauses_and_resumes` | `omni agent pause` freezes its cgroup and `resume` thaws it |
| `agent_stop_is_taken_back_by_undo` | `omni agent stop` is recorded in the ledger, and `omni undo` starts it again |
| `agent_removes_cleanly` | removed, its package, unit and process are gone; purged, so is its state |
| `modeld_stops_cleanly` | stopping it leaves nothing listening and nothing failed |
| `builds_and_installs` | `omni ask` builds a capability and dpkg installs it |
| `reach_is_exact` | its unit names only the source (read-only) and the destination (read-write) |
| `timer_enabled` | the nightly timer is enabled and running |
| `unit_really_backs_up` | **systemd runs the unit inside its sandbox, and the files arrive byte for byte** |
| `asking_again_builds_nothing` | asking twice doesn't build a second one |
| `remove_leaves_it_clean` | `apt remove` takes the units and enablement away and leaves the backups |
| `reasking_after_remove_rebuilds` | after removal, the machine no longer claims to have it |
| `refuses_someone_elses_directory` | an ordinary user's install refuses to take over a directory holding root's backups |
| `user_builds_and_installs` | `sudo omni ask`, typed by an ordinary user in their own login shell, builds a capability for *them* |
| `user_unit_runs_as_the_user` | its unit has `User=` that user and reads their home, even though sudo gave omni root's `$HOME` |
| `user_unit_really_backs_up` | a 0600 file in their 0750 home is copied as them into a 0700 directory they own |
| `agent_proposes` | an account whose only sudo rule is `omni mcp` proposes a change over MCP; asking for a part that doesn't exist is turned away |
| `nothing_changes_before_approval` | the proposal is recorded, and nothing is installed or created |
| `agent_cannot_do_anything_else` | that account's `omni approve`, `omni ask` and `omni undo` are all refused by sudo |
| `approval_needs_a_terminal` | `omni approve` with no terminal is refused, even for root |
| `person_approves` | a person approves it at a terminal, and it is installed |
| `agent_change_really_runs` | systemd runs the approved change, and it copies the agent account's files byte for byte |
| `undo_takes_it_back` | `omni undo` uninstalls it and leaves no unit behind |
| `ledger_tells_the_story` | `omni changes` shows the whole history, and its hash chain is intact |
| `device_without_a_driver_is_noticed` | QEMU's `usb-ccid` smart-card reader, which no Linux driver claims, is reported by `omniad` as a device with no driver |
| `the_ladder_hands_it_to_an_agent` | `omni fix` finds nothing in the kernel for it and says a coding agent can write a userspace driver, which a person approves |
| `agent_writes_a_driver` | over `omni mcp` the agent lists the unclaimed device, reads its descriptors, and proposes a driver; nothing is installed |
| `person_approves_the_driver` | a person approves it at a terminal; it is packaged, installed, and its own test passes on the device before it is kept |
| `driver_has_its_device_and_nothing_else` | **the driver runs as a dynamic user in `/omnia.slice/omnia-drivers.slice/`, its `/dev` holds only its device's usbfs node, that node belongs to the driver's group alone, and it read the device's real descriptor** |
| `undo_removes_the_driver` | `omni undo` purges it: the unit, the udev rule and the group are gone and the device is unclaimed again |
| `agent_writes_a_port_driver` | with the self-test playing a device on ttyS2, wired to ttyS1, the agent lists the ports and proposes a driver for ttyS1; proposals for the console's port and for the port in use are refused |
| `person_approves_the_port_driver` | approved, its test talks to the device on the other end of the wire and gets the device's answer before the driver is kept |
| `port_driver_has_its_port_and_nothing_else` | **the driver runs as a dynamic user in `omnia-drivers.slice`, its `/dev` holds ttyS1 and no other port, the port is its group's and no longer `dialout`'s, and the device answered it** |
| `undo_gives_the_port_back` | `omni undo` removes it, and ttyS1 is `dialout`'s again |
| `update_takes_a_signed_release` | **from a signed repository on a disk QEMU attaches, `omni update` moves every Omnia package to `+update1` together, `omniad` runs after, the new packages are kept for the next undo, and an undo is offered** |
| `an_update_that_breaks_omniad_is_taken_back` | **an update whose `omniad` crash-loops is noticed by its restart count and taken back by `omni update` itself: every package is at `+update1` again and `omniad` runs** |
| `an_update_signed_by_anyone_else_is_refused` | a repository signed by a key the machine does not trust is refused while the lists refresh, and nothing changes |
| `installer_puts_omnia_on_a_disk` | **live only: the session started from the ISO written on a USB drive and was copied into memory (`toram`, as the Install entries do). `omnia-install --list-disks` offers that same drive as `USB` and `(holds the Omnia ISO)`, nothing still has it mounted, and `omnia-install` installs onto it and says to leave it plugged in. The disk has GRUB for BIOS and UEFI, a root named by UUID, `bpf` in the kernel's LSM list, the user in `sudo` with a hashed password, Omnia's kernel module, and no live-boot or installer left. The next boot runs from that disk** |
| `undo_takes_the_update_back` | `omni undo` on the first update puts every Omnia package back to the version the image shipped, from the image's own cache |

### What it found

The first boot passed 11 of 15. Every failure was a real bug that unit tests,
lintian and the forge's own proof had all missed:

- **The BPF objects were empty.** The Makefile's link step truncated them and
  hid the error. See `kernel/BUILDING.md`.
- **The backup capability could never have run.** Its unit listed the
  destination as both read-only and read-write; systemd applied read-only and
  `cp` failed with EROFS. The proof missed it because it runs `cp` in a scratch
  directory, outside the unit.

Checking the unit's syscall filter before the next boot found a third: the
filter denies `chown`, and `cp --archive` running as root treats that as fatal.
`snapshot` now uses `--no-preserve=ownership`.

Three more turned up while building the packages, before anything booted:

- the unit's `ExecStart` carried a literal `~`, which systemd doesn't expand
- the destination directory didn't exist, so the unit would have died with
  226/NAMESPACE
- the timer was never enabled

That's six defects between "the proof passed" and "the backup works". The
forge's proof still tests the command, not the unit, so this boot test is what
catches that class of bug today.

Adding the ordinary-user case (decision 24) found a seventh, and it was a
privacy leak. `cp --archive src/. dest/` copies the source directory's mode
onto the destination on every run. `~/Pictures` is 0755 and photos are 0644,
private only because the home above them is 0750. So after one backup, anyone on
the machine could read them in `/var/backups`. The package had made the
directory 0700; the first run reset it to 0755. `snapshot` no longer preserves
modes, so every file gets its source mode masked by the unit's `UMask=0077`.
The self-test now asserts the backup is 700/600.
