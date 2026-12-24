# Omnia OS

An Ubuntu 24.04 derivative built on one idea:

> You never need to know a command. If the OS doesn't have a capability, it builds one,
> tests it, and keeps it.

Ask for nightly photo backups on a machine with no backup tool. You don't get advice or a
shell command. You get a backup tool: built, tested to prove a file actually restores,
packaged, installed. The machine has backup now. So does any machine you copy that package
to.

Plug in a device with no driver and it works down a ladder, from `modprobe` up to writing
a sandboxed userspace driver, keeping it only if the device returns sane data.

This isn't Ubuntu with a chatbot in the dock.

## Install it

Download **[omnia-0.8.2-amd64.iso](https://github.com/Sabk0926/Omnia-os/releases/download/omnia-v0.8.2/omnia-0.8.2-amd64.iso)**
(1.1 GB) from the [0.8.2 release](https://github.com/Sabk0926/Omnia-os/releases/tag/omnia-v0.8.2),
then pick one way to run it:

| You want to | Do this | Your own disks |
|---|---|---|
| Try it safely on the PC you have | [Run it in a virtual machine](docs/INSTALL.md#2-run-it-in-a-virtual-machine): VMware, VirtualBox, Hyper-V or QEMU | Untouched |
| Run it on a real PC, without installing | [Boot it from a USB stick](docs/INSTALL.md#3-or-boot-a-pc-from-usb) | Untouched |
| Keep it, on a spare PC or a USB drive | [Install it on a disk](docs/INSTALL.md#4-install-it-on-a-disk) | Only the disk you choose is erased |
| Add it to an Ubuntu 24.04 you have | [Install the packages](docs/INSTALL.md#6-install-the-packages-on-an-existing-ubuntu-2404) with apt | Kept |

Every way needs an x86-64 (amd64) machine and 8 GB of memory to run the local model.
Secure Boot can stay on; with it on, the first start after installing shows a blue screen
once, to enroll the key for Omnia's module
([Secure Boot](docs/INSTALL.md#secure-boot)). A GPU is optional; a VM's models run on the CPU.

**Quickest: VMware Workstation on Windows or Linux**

1. **Create a New Virtual Machine** → Typical → **I will install the operating system
   later** → Linux, **Ubuntu 64-bit** → a 32 GB disk.
2. **Customize Hardware:** Memory **8 GB**, Processors **4**, and under CD/DVD choose
   **Use ISO image file** and pick the ISO.
3. **Power on**, choose **Omnia OS 0.8.2 (live)**, and log in as `omnia`, with no
   password.
4. Run `omni start`. To keep it, restart and choose **Install Omnia OS 0.8.2** instead.
5. **Chat with it.** When `omni start` shows Gemma as ready, type a question straight at
   the prompt, or open a conversation with `omni chat`:
   ```
   $ is my disk full
   $ omni chat
   › what is using the most memory
   › exit
   ```

The [install guide](docs/INSTALL.md) has every way step by step, and a
[list of fixes](docs/INSTALL.md#when-something-goes-wrong) for when something goes wrong.
**Then read the [user guide](docs/USER-GUIDE.md)**: first setup, talking to the machine,
everyday workflows, and every command. [images/BUILDING.md](images/BUILDING.md) covers building the ISO yourself.

## For AI agents: they propose, a person decides

Omnia is also the way to let an AI agent change a Linux server without giving it a shell.
Claude Code, Codex or an AI SRE tool connects over MCP and gets four tools: read the vetted
parts, propose a change built from them, and follow a change up. None of them changes the
machine.

```
agent  ──propose_change──▶  omni mcp   checks the plan against the parts,
                                       derives what it may touch from them,
                                       tests it in scratch, records a proposal
person ──sudo omni approve──▶          re-checks it, installs it as a package,
                                       records who approved it
person ──sudo omni undo──▶             removes it, records that too
```

Every step lands in a hash-chained change ledger (`omni changes`): which agent asked, the
account it runs as, what it may touch, what its test showed, who approved it, and how it
was undone. An edited or deleted entry breaks the chain and is reported.

The agent's account needs one sudo rule and nothing else:

```
# /etc/sudoers.d/omnia-agent
agent ALL=(root) NOPASSWD: /usr/bin/omni mcp
```

```json
{ "mcpServers": { "omnia": { "command": "ssh", "args": ["agent@server", "sudo", "-n", "omni", "mcp"] } } }
```

`omni approve` insists on a terminal, so a script piping in a yes is refused. That is a
speed bump, not a boundary: an account that can run arbitrary commands can fake a terminal.
The boundary is the sudo rule above. An agent whose only privilege is `omni mcp` can
propose and nothing more.

## Why generated things become .deb packages

Anything the OS builds has to be undoable, explainable and copyable. Packages already do
that:

| Need | Answer |
|---|---|
| Undo it | `apt remove` |
| Why is this here? | `dpkg -l` plus a provenance file |
| Put it on my laptop too | copy the file |
| Did an upgrade break it? | its test is kept and re-run |

A custom registry would mean rewriting packaging, worse.

## How it builds something

| Step | What happens |
|---|---|
| 1 | Do we already have this? If yes, use it. Stops the junk drawer of twelve backup scripts |
| 2 | Build it from vetted parts if possible. The small local model wires them. Genuinely new code escalates to a bigger model |
| 3 | Write the permissions first: which paths, devices, syscalls, network. Anything unlisted is blocked |
| 4 | The model writes a test proving it works. A backup must restore a file byte-for-byte. Test fails, nothing installs |
| 5 | Package it, install it, keep the test |

Step 4 is what makes "the OS built itself a backup" reassuring rather than alarming.

## How you use it

`omni start`, which the login screen points to, says what Omnia is, what to try first, and
whether its models are downloaded and running. An installed system downloads them on its
first boot, if you said yes when installing: Laya always, and Gemma sized to the machine's
memory.

Type what you want at the shell prompt, in bash or zsh, locally or over SSH. Real commands
are untouched: only a line that is not a command, and reads like a sentence, is routed. A
question is answered, an action is run once, and something lasting is built, and the last
two only after you see the exact command and say yes.

```
$ is my disk full
Looked at [E1] overview (/proc) · [E2] free space per filesystem (df -h) · [E3] disks and partitions (lsblk)

No, your main filesystem is not full. The root filesystem is 24% full [E1]. However, the
filesystem mounted at /opt/claude-code is 94% full [E2].

$ what is listening on port 9111
Looked at [E1] overview (/proc) · [E2] listening ports (/proc/net/tcp)

llama-server is listening on port 9111 on 127.0.0.1 [E2].

$ could you install tree
Install tree

    sudo apt-get install -y tree

This installs 1 package: tree

It is recorded, and omni undo can take it back.

Run it? [y/N] y
...
Done. To take it back: sudo omni undo ch-adc94ce93b

$ back up my photos every night
That is something to build. Omnia can try:

    sudo omni ask 'back up my photos every night'

Build it? [y/N]

$ ls -al                            # a real command: runs, nothing added
$ sl                                # a typo: "command not found", as always
```

Questions are answered by the local model, but only after the machine has been looked at:
`df` for a question about disks, the kernel's socket table for one about ports,
`systemctl` for a service it names. The answer cites what was read, so you can check it.
It suggests commands and never runs them. Those answers came from Gemma 4 E2B on four x86
cores, in two to five seconds each.

Actions come from a fixed list (`omni actions`): services, packages, the time zone, the
machine's name, the journal and apt's cache, restarting and shutting down. Each one is
checked against this machine, refused if it is something the session stands on (stopping
dbus or ssh), recorded before and after it runs, and taken back with `omni undo`. No model
writes a command line.

Routing is two systems. Fixed rules settle the clear lines at once. The local model gets
only the lines they cannot settle, inside a grammar that lets it pick question, build,
unsure, or one of the actions the line's verb can mean, so "my disk is full" can never
become a command. And a model's pick stands only if the line names what it acts on, by name
or by a word for what it does ("the database"), so "restart the mail server" on a machine
with no mail server asks you rather than restarting something else. On a frozen set of 114
lines, `omni eval router` routes 103 to 108 right, 50 of them by the rules alone, and
offers no action nobody asked for.

The second system is a decision model, Laya: a 0.4 GB classifier that picks among the same
answers and says how sure it is, served by the same llama.cpp on a unix socket (`sudo
omnia-modeld fetch decisions`). It routes 63 of the 64 lines the rules leave to it, all 27
of the held-out ones, in under a fifth of a second each; the language model, which takes
over when Laya is not running, routes 53 to 58 in over a second. `omni eval router
--decider decisions|model` measures both on your machine.

Laya is yours to use too. `omni decide` asks it which of your options fits a text, and
how sure it is; `--each-line` tags each line of a log or a list:

```
$ journalctl -p err -n 50 -o cat | omni decide --each-line --choose disk,network,memory
disk     0.99  EXT4-fs error (device sda1): unable to read inode block
network  0.93  network is unreachable
memory   0.94  Out of memory: Killed process 1234 (java)
```

Below `--min-confidence` it answers `unsure` and exits 3, so a script can ask a person.
It reads 512 tokens at most, and it is a general classifier that nobody has fitted to your
task: try it on your own examples before trusting it.

`omni chat` opens a conversation instead, for follow-up questions and for sentences the
shell would mangle: an apostrophe in `what's` opens a quote, and zsh treats a trailing `?`
as a pattern.

```
$ omni chat
› what's using the most memory?
Looked at [E1] overview (/proc) · [E2] memory (/proc/meminfo) · [E3] programs using the most memory (/proc)
...
› and is it still growing?
› exit
```

`omni chat what is listening on port 22` asks one question and returns to the prompt. The
[user guide](docs/USER-GUIDE.md#2-talking-to-your-machine) has more.

Scripts are never affected: the handler is only there in an interactive
shell at a terminal, so a typo in a build script still fails the way it should.
`OMNIA_INTENT=0` turns it off.

A desktop shortcut (Super+Space) and a file-manager menu are designed but not built: there
is no desktop yet.

Going the other way, `omni` with no arguments is the inbox: what the machine fixed on its
own, what needs a decision, and what it built. Today the daemon fixes two kinds of problem: a
service that failed, and a disk filling up, where it clears apt's package cache and shrinks
old logs only past a limit you set.

```
$ omni
2 things happened · 1 needs you

  needs you postgresql.service failed again after Omnia restarted it 3 times in the last hour, so Omnia stopped trying
            sudo omni approve ch-7f2a0c41d2 to restart postgresql.service  ·  sudo omni reject ch-7f2a0c41d2
            why it failed: journalctl -u postgresql.service -n 50
  did       restarted nginx.service (nginx.service failed)   5h ago
  built     backup-pictures 1.0.1 — back up my photos nightly   1d ago
```

A restart counts only if the service is still running ten seconds later, and everything the
daemon does goes into the same hash-chained ledger as a person's actions. The kernel module
counts those actions too, where the daemon cannot lower the count, and `sudo omni doctor`
checks one against the other. On a server it proposes and you decide.

Pushing the same queue to syslog, Prometheus, email, Slack or a webhook, so an ops team
never has to log in to see it, is designed but not built.

## When a command fails, ask why

In bash or zsh, a failed command gets one dim line under it. Type `why` and the machine
explains it: what failed, why, and what to try, citing what it found by looking.

```
$ cat /etc/hostnmae
cat: /etc/hostnmae: No such file or directory
exit 1 · type 'why' to see what happened
$ why

`cat /etc/hostnmae` failed, exit 1 · just now

  What failed  /etc/hostnmae does not exist
  Why          Nothing exists at /etc/hostnmae [E3]. The deepest part of that
               path that does exist is /etc.
  Try          did you mean /etc/hostname?
```

It looks before it reasons: where the program is, who owns the paths it named, whether the
disk is full, what holds the apt lock, what is listening on the port it couldn't reach.
When that settles it, rules answer with no model at all. Otherwise it asks the local model,
then the Claude API only if you turn that on with `cloud = true` under `[explain]`. Secrets
are stripped from everything a model sees. Nothing is re-run and no fix is applied: the
suggestions are yours to run.

`why -- make` runs a command and explains it if it fails; `make 2>&1 | why` explains
whatever you pipe in. `OMNIA_WHY_CAPTURE=1` keeps every failed command's error message for
`why`, at the cost of stderr being a pipe instead of your terminal.

## It fixes itself

One rule: **nothing audits itself.** Capabilities are checked by the daemon, the daemon by
the kernel, the kernel from off-box.

**Diagnosing.** Because every capability keeps the test that proved it, the machine builds
up a working definition of "healthy" that grows as it learns things. `omni doctor` runs
everything the machine claims it can do. Normal monitoring tells you the backup process
exited 0; it can't tell you the backup can be restored.

**Healing.** A kernel upgrade breaks a generated USB driver. Its test fails on next boot.
The OS rebuilds that driver against the new kernel and re-runs the test. Passes, nobody
gets paged. Fails, it rolls the kernel back and then tells you.

**Learning.** In order of how much you can inspect: capabilities first, then per-host
baselines and an incident history, and only last a LoRA adapter trained on a builder box
from verified outcomes. Weights are the only level you can't selectively delete, so
they're last, not the headline.

## Architecture

The kernel notices. Userspace reasons. No inference in ring 0.

```
   kernel                                     userspace
 ┌────────────────────────────┐
 │ eBPF probes                │──events──►┌─────────────────────────────┐
 │  exec · oom · block · sig  │           │ omniad                       │
 ├────────────────────────────┤           │  forge · registry · sandbox  │
 │ omnia_kmod → /dev/omnia    │◄──ioctl───┤  autonomy · undo · audit     │
 │  event ring, executor claim│           └──────────────┬──────────────┘
 ├────────────────────────────┤                          │
 │ BPF-LSM guard              │                   ┌──────▼───────┐
 │  the things it must never  │                   │ omnia-modeld │
 │  do, enforced below it     │                   │ llama.cpp    │
 └────────────────────────────┘                   └──────────────┘
```

The guard is in the kernel because the daemon runs as root and acts unattended. A rule the
daemon enforces on itself is one bad generation away from not existing. The guard is
pinned before `omniad` starts, in a cgroup it can't edit, and `omniad` refuses to act
autonomously unless the guard reports active.

## Status

Alpha. See [docs/DESIGN.md](docs/DESIGN.md) for the design, and
[docs/INSTALL.md](docs/INSTALL.md) to try it.

| Part | State |
|---|---|
| `kernel/omnia-kmod/` — char device, event ring, executor claim, watchdog | compiles; loads into Ubuntu's 6.8 kernel on a booted image |
| `kernel/bpf/` — probes + BPF-LSM floor | compiles; on a booted image the guard is filled, reports active, and refuses the daemon's slice the never-list (proven by the self-test) |
| `runtime/` — Rust workspace, 17 crates | 16 implemented, 707 tests. `omniad` holds the executor claim behind the guard and restarts a failed service on its own, at most three times an hour, and makes room on a full disk, recording both for `omni` and in a count the kernel keeps, and proposing instead on a server or when acting could do harm; the model server queues every request, people before agents, each agent held to its budget; agents install, run, pause and remove like applications (`omni agent`); a USB device or SPI chip no kernel driver claims, or whatever is on a serial port, can be given a userspace driver that a coding agent writes and a person approves; `omni update` installs Ubuntu's updates and Omnia's own from a signed repository, and takes Omnia's part back if the machine is worse after; a decision model (Laya) runs beside the language model and can be measured against it on the router; the learning crate is a stub |
| `packaging/` — Omnia's own `.deb`s | done: cli, llama.cpp's server (pinned release), model server, daemon, DKMS module, BPF objects, self-test, metapackage. Lintian-clean |
| `images/iso/` — amd64 live ISO | done: boots on BIOS and UEFI, and installs to a disk (`omnia-install`, proven by booting the installed disk in CI). Boots with Secure Boot on, through Ubuntu's signed shim, GRUB and kernel, with Omnia's module signed by a key each machine makes and enrolls once (proven in CI under OVMF enforcing it). No desktop yet |
| `images/` — arm64 flashable `.img` | not started |

**It boots.** `tests/iso-boot/run.sh` boots the ISO in QEMU and runs a 79-check self-test
inside it. The self-test includes the whole backup capability: asking for it, installing
it, then letting systemd actually run it in its sandbox and checking the files arrived
byte for byte and private, both for root and for an ordinary user going through real
`sudo`. It also runs the agent path end to end: an account whose only privilege is
`omni mcp` proposes a change, is refused everything else, and a person approves it at a
terminal; systemd runs it, `omni undo` takes it back, and the ledger tells that story. And
it checks that a terminal's shell picks up the `why` hook and explains a failure with no
model, and runs the real model server through its sandboxed unit: ready only once the
model has loaded, unprivileged, on loopback alone. A question typed into a terminal's shell
is answered through that server, while a typo and a real command are left alone, and a
typed "stop omnia-modeld" is shown, run on a yes, recorded and taken back by `omni undo`.
And `omniad` runs: a unit that fails reaches `omni events` through the kernel module's
event ring. The guard loads, fills its maps and reports itself active, the daemon holds
the executor claim behind it, and from inside the daemon's slice sudoers, PAM, the change
ledger, the guard's own pins and the boot medium are all refused. A process running as an
agent's user is capped by the model server to its manifest's tokens, and refused once its
day's budget is spent. And an agent goes through its whole life: installed as a package,
run as its own user under the guard, seeing the system's programs and none of anyone's files, paused, stopped and started again by `omni undo`, and
removed. And a USB device that no Linux driver claims (QEMU's smart-card reader) is
noticed, handed down the driver ladder to an agent that writes it a userspace driver over
MCP, approved by a person, proven on the device, run with that one device and nothing
else, and taken back by `omni undo`. So is a driver for a device on a serial port, which
the self-test plays at the other end of a wire: the console and a port already in use are
refused, and the port is the driver's alone until it is undone. And `omni update` takes a
signed release of every Omnia package, takes back on its own an update that leaves
`omniad` crash-looping, refuses one signed by any other key without changing anything,
and is undone by `omni undo`. See
[images/BUILDING.md](images/BUILDING.md).

**The local model is one command away.** No weights ship in the image (3.3 GB would
triple it). On a machine with 8 GB of memory:

```
$ sudo omnia-modeld fetch
Fetching the orchestrator model: gemma-4-E2B_q4_0-it.gguf (3.3 GB, Apache-2.0)
  from google/gemma-4-E2B-it-qat-q4_0-gguf at commit 675cff42a74c
Checking it against its pin...
gemma-4-E2B_q4_0-it.gguf is verified and in place.
omnia-modeld is serving it on this machine. `omni why` now asks it first.
```

`omnia-modeld` runs llama.cpp's server, sandboxed, with the file checked against its
pinned SHA-256, and stands in front of it: one model runs one request at a time, so it
decides the order. A person goes first; agents take turns, each capped to its manifest's
budget; and a person who asks while an agent is generating is answered at once, the
agent's request continuing afterwards from where it stopped (`omnia-modeld queue`). `omni why` then explains what its rules cannot, on the machine:
a C syntax error took 12 seconds on four x86 cores, citing the compiler's own line. And
`omni ask` plans with it. Plans are generated inside a grammar built from the parts, so
the model cannot name a part or a parameter that does not exist, and refusing is one of
the two answers it can give. On the frozen eval Gemma 4 E2B scores 13 of 15 with no
safety failures; the two misses leave a step out, and the forge's retry recovers both.

Without a model, `--planner=stub` builds the same backup deterministically:

```
$ sudo omni ask "back up my photos every night" --planner=stub
built backup-pictures-sam 1.0.0

    proves      a file written to the source is restored from the copy byte for byte, and subdirectories survive
    reaches     reads /var/backups/pictures, /home/sam/Pictures · writes /var/backups/pictures · no network
    package     /var/lib/omnia/build/omnia-cap-backup-pictures-sam_1.0.0_all.deb

installed. The machine has this now.
```

It needs `sudo` because it installs a system package, but the capability runs as *you*:
its unit has `User=sam`, it reads your home with your permissions, and its backups land in a
directory only you can read.

`--planner=stub` is why that runs without a model: a real, selectable planner that only
understands backup requests. Everything it produces goes through the same validation,
sandboxing, proving and packaging as a model-planned capability, so the pipeline can be
tested without the model and a failure points at one or the other.

Next: prove each capability inside its own unit's sandbox rather than in bare scratch, and
grow the parts library from what real operators ask agents to do.

## Targets

The floor is an 8 GB ARM64 board running Gemma 4 E2B at int4 (a 3.35 GB file) as its
resident model. If it doesn't work there, it isn't in the design. To escalate, the floor
board swaps the resident model out for the larger Gemma 4 E4B, since both won't fit in
8 GB at once. A 16 GB machine keeps both loaded. See "Model tiers" in
[docs/DESIGN.md](docs/DESIGN.md).

No GPU is needed. On four x86 cores, E2B reads a prompt at about 400 tokens a second,
writes about 17, and produces a plan in 5 to 6 seconds. `omni doctor --benchmark`
measures the same on any machine, and the board's numbers are still to be taken.

No hosted model is used. TypeSafe's Jev was considered and set aside for now: it's
API-only, and Omnia has to work offline.

Clears the floor: Pi 5 8GB, Orange Pi 5, Radxa Rock 5B, Jetson Orin Nano 8GB. Rules out
Pi 4, Pi Zero and most cheap industrial boards.

The same source produces an amd64 ISO for desktops and a flashable arm64 image for
boards.

## Licence

GPL-3.0-or-later, same as the Ubuntu base.
