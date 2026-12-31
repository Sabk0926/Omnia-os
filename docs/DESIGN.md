# Omnia OS design

Working document. Records what we decided and why, plus what's still open.

## What we're building

An Ubuntu 24.04 derivative where you never need to know a command, and where the OS
builds capabilities it doesn't have.

Ask for nightly photo backups on a machine with no backup tool. It builds one, tests that
a file actually restores, packages it as a `.deb`, and installs it. The machine now has
backup. So does any other machine you copy that package to.

## The problem this has to solve

The OS needs freedom to invent things it doesn't have. It also needs to remember what it
invented. Those pull against each other.

Without discipline you get twelve half-working backup scripts, three of them running at
once, and a machine nobody can explain a year later.

Without freedom you get something that only does what someone anticipated.

**The fix: building ends in declaring, not in running.** Every generated capability
becomes a `.deb`. That gives us:

| Need | How `.deb` answers it |
|---|---|
| Undo it | `apt remove` |
| Why is this here? | `dpkg -l` plus a provenance file |
| Put it on my other machine | copy the file |
| Did it break? | its test is retained and re-run |

Building a custom registry would mean reimplementing packaging, badly.

## How a capability gets built

Any request goes through the same five steps. A request can come from you typing, or from
an event that implies a need (a device appeared, a disk is filling).

| Step | What happens |
|---|---|
| 1. Look it up | Do we already have this? If yes, use it. This is what stops the junk drawer. |
| 2. Plan | Can we build it from vetted parts? The small local model wires them together. If it needs genuinely new code, escalate to a bigger model. |
| 3. Write the permissions | Before any code: exactly which paths, devices, syscalls and network it needs. Anything not listed is blocked. |
| 4. Prove it | The model writes a test that proves the capability works. A backup must restore a file byte-for-byte. If the test fails, nothing gets installed. |
| 5. Declare it | Build the `.deb`, install it, register it. Keep the test and re-run it on every upgrade. |

Step 4 is the important one. It's the difference between "the OS built itself a backup"
being reassuring or alarming.

### Parts library

Vetted building blocks the small model composes: `snapshot`, `schedule`, `encrypt`,
`sync`, `watch-path`, `notify`, `http-fetch`, `usb-bulk`, `i2c-read`, `spi-xfer`,
`serial`, `framing`, `archive`, `verify-restore`.

The 8 GB floor runs Gemma 4 E2B at int4 (decision 22). That's meaningfully better than
the 1.5B the old 4 GB floor allowed: better at structured output, tool-call formatting and
multi-step planning.

It still can't write a correct backup daemon, and neither can a 7B. That's why the parts
library stays the primary path. Note what changed though: at 4 GB the library was forced
on us, at 8 GB it's a choice. We're keeping it because composing tested parts is
verifiable and generating a critical daemon from scratch isn't, regardless of model size.
The library grows once, centrally, for everyone.

### Model tiers

| Tier | Build | File | Where | Job |
|---|---|---|---|---|
| initramfs | **not pinned** — Gemma 4 has nothing this small | ~1 GB target | boot partition, opt-in | Boot-failure triage before the rootfs is up |
| **orchestrator** | **`google/gemma-4-E2B-it-qat-q4_0-gguf`** | **3.35 GB** | resident | **The floor. Everything the OS depends on must work here** |
| desktop | `google/gemma-4-E4B-it-qat-q4_0-gguf` | 5.15 GB | loaded on demand | Harder planning, rung 5 driver generation |
| large | `google/gemma-4-12B-it-qat-q4_0-gguf` | 6.98 GB | resident, on a GPU | The same, better: a machine with a GPU that holds it |
| xlarge | `google/gemma-4-26B-A4B-it-qat-q4_0-gguf` | 14.44 GB | resident, on a GPU, its experts in memory if they do not fit | A 26B mixture of experts, 4B active per token: a large GPU, or a smaller one beside plenty of memory |
| cloud | — | — | opt-in, off by default | Escalation when local can't |

Only the language-model file is fetched (decision 28: no weights ship in the image).
Each repo also carries an `mmproj` file (~1 GB for E2B and E4B), which holds the image
and audio encoders. Omnia plans from text and never loads them, so they are never
downloaded.

`omni doctor --benchmark` measures the served model on whatever machine runs it: prefill
cold and from the cache, generation, one real plan, and the server's memory. On a 4-core
x86 VM (Xeon at 2.1 GHz with AVX-512), not the floor board, E2B gave:

| | |
|---|---|
| Load | 2 s from page cache, 2 minutes from a cold disk |
| Prefill, cold | 390–480 tokens a second (510 tokens in 1.1–1.3 s) |
| Prefill, cached prefix | 98% of the prompt reused, 0.08 s |
| Generation | 16–18 tokens a second |
| One plan attempt | 5–6.5 s, valid |
| Memory | 5.2 GB resident: 1.9 GB the server's own, 3.4 GB the mapped model file |
| `omni why`, estimated | about 9 s for a 150-token explanation |

The mapped file is the part the kernel can drop under pressure and read back, so the
floor that matters is the 1.9 GB, plus the file's pages whenever the model is answering.
The benchmark's cached case reuses more of its prompt than real requests do (62–67%,
below), because its changing half is a few words. The board's numbers are the ones that
decide the design, and running the same command there is how to get them.

**The prefix cache needs `--swa-full` on Gemma 4.** Gemma 4 interleaves sliding-window
attention layers with global ones, and by default llama.cpp keeps only the window for
those, which it cannot roll back to a shared prefix. So consecutive requests with the same
system prompt reused 0% of it and re-read the whole prompt every time: the KV cache reuse
this section calls the highest-leverage optimisation was not happening at all. With
`--swa-full`, which `omnia-modeld` now passes, the same requests reuse 62–67% and prefill
halves (1.2 s to 0.4–0.6 s on the x86 VM), for 92 MiB more memory. On the floor board,
where prefill is the slow part, the saving should be proportionally larger; it is still to
be measured there. Models without sliding windows ignore the flag.

**Granite 4.2 3B was measured against E2B and not adopted.** IBM's Apache-2.0 3B is a
third smaller (2.1 GB at Q4_0) but scored 9 of 15 on the frozen set to E2B's 13, on three
runs each: every backup plan stopped after its first step. Its hybrid Mamba layers also
read new prompt tokens at about 58 a second on the same CPU, against about 400 for E2B,
which is the wrong trade for a prefill-bound workload. It never planned where it should
have refused, so it is a safe fallback, not a better floor.

**The pin blew the old memory budget, and that's written down rather than rounded
away.** The tiers were sized for a 3-4B at ~2-2.5 GB resident. E2B's file is 3.35 GB.
llama.cpp memory-maps the file, so resident memory depends on which pages are actually
touched, and nobody has measured it on the floor board yet (`omni doctor --benchmark`
reports it). Until someone does, plan around the file size. That measurement should become a retained test, like the realtime
jitter test, and be re-run whenever the model changes.

It also changes escalation on the floor board. An E2B resident at ~3.4 GB plus a 5.15 GB
E4B comes to more than 8 GB, so an 8 GB machine can't hold both at once. It escalates
by swapping — unload the orchestrator, load E4B, answer, swap back — or by going off the
box to a builder or to cloud. The earlier claim that the floor board can keep its
orchestrator resident and load a 7B beside it doesn't survive this pin. 16 GB machines
can do both.

## Decisions

| # | Decision | Why |
|---|---|---|
| 1 | Kernel notices, userspace reasons | No floating point in ring 0, no forked kernel, keeps stock Ubuntu kernel updates and Secure Boot |
| 2 | 8 GB ARM64 board is the floor | If it doesn't work there it isn't in the design. Buys a resident orchestrator (decision 22) with room for the OS and its capabilities beside it |
| 3 | One deb source, two image builders | amd64 ISO for desktops, arm64 `.img` for boards, one rootfs recipe |
| 4 | Autonomy as far as things can be undone, and set per profile | See decision 15 for the reversibility line, and 16 for why `server` defaults lower |
| 5 | Rust userspace, C for module and BPF | Shell integration pays interpreter startup per keypress (~250ms on a Pi vs ~2ms). CPython is 55 MB in the initramfs vs ~3 MB. Python also can't read BPF ringbufs without a C shim. Decision 25 once made an exception for a decision model and no longer needs to |
| 6 | Build from parts *and* escalate to a big model | Composing tested parts is verifiable; generating a critical daemon from scratch isn't, at any model size. Escalation covers what parts can't express |
| 7 | Generated code declares its permissions up front | Renders into systemd hardening plus seccomp. Reuses a mature sandbox instead of writing one |
| 8 | Prefer userspace drivers | You can kill a userspace driver. There's no sandbox for a kernel module |
| 9 | Nothing is kept until its test passes | "The backup ran" and "the backup can be restored" are different claims |
| 10 | Nothing audits itself | A broken component's report on itself is worthless. Each layer is checked by the one below it |
| 11 | Learn per-host baselines, not fixed thresholds | A limit that's right for a desktop is wrong for a fanless board in a hot cabinet. Gradual failures cross no threshold |
| 12 | Hash-chained audit plus a kernel cross-check | Makes tampering detectable with no external infrastructure |
| 13 | Learn in capabilities first, weights last | Capabilities can be inspected, reverted and deleted. Weights can't |
| 14 | Adapters train on a builder box, not on the board | 8 GB still can't train. Training data is structure, not file contents |
| 15 | Curated driver sources act alone; arbitrary repos don't | A backdoored driver that ran as the kernel isn't undone by uninstalling it |
| 16 | One machine profile sets autonomy, latency and model tier together | Three orthogonal knobs is a matrix nobody configures correctly |
| 17 | `server` defaults to propose-only | Ubuntu's biggest install base is multi-tenant production. The risky default shouldn't be the one that ships there |
| 18 | The builder is a role, not separate software | Keeps "one deb source" true. Any machine with the hardware can be one, and none is required |
| 19 | `realtime` nodes keep a resident model where the hardware can isolate it | Affinity alone doesn't stop bandwidth and cache contention, but AMP, MPAM/RDT and NPUs do. The node proves its own timing rather than trusting a spec sheet |
| 20 | Natural language lives in `command_not_found_handle`, interactive shells only | Real commands resolve first and are never touched. A typo in a script must still fail loudly |
| 21 | One inbox, three renderers | Terminal, push to existing tools, then web UI. Same data model. The web UI goes last because it is an authenticated network surface on a box running an autonomous root daemon |
| 22 | Gemma 4 for the local tiers: E2B orchestrator, E4B desktop | Apache-2.0 and ungated, so it ships inside an image with no download token and no use policy passed on to users. Google publishes quantization-aware-trained q4_0 GGUFs, which hold up better at int4 than quantizing afterwards. US origin keeps it clear of procurement rules that bar Chinese-origin models, whether or not the weights run locally. Chosen over Qwen3.5-4B (Chinese origin; stays a supported swap) and Phi-4-mini (a generation older). A tier is still a role, not a filename |
| 23 | No hosted decision model for now, including TypeSafe's Jev | Jev is a closed API: no weights, no offline mode, 70-500 ms over the network. That breaks offline operation and sends user content off the machine. Its documented weak spots — counting, numeric precision, ordering dates — are exactly what autonomy triage runs on. Open-weight models with Jev's interface have since shipped (Kev, Laya), and decision 25 runs one locally. The one plausible fit for Jev itself is a second opinion on whether the catalogue can satisfy an intent, and only in the opt-in cloud tier |
| 24 | A capability runs as the user who asked for it | A backup of someone's photos should have exactly their access. Root with no capabilities can't enter a 0750 home, and giving root more would widen every unit to reach one user's files. Asking still needs root, since it installs a system package, so `sudo omni ask` builds for the person who ran sudo. `SUDO_USER` is trusted only when omni really is root, and the home comes from the user database, because sudo sets `$HOME` to root's. The package hands its destination to the user, mode 0700, and refuses to take one that already holds someone else's files. Capabilities are named and deduplicated per user, so two users' backups never collide in dpkg or in the registry |
| 25 | The decision model runs in Omnia's own llama.cpp, as a second server beside the language model | This decision first allowed Python for it, because the open decision models shipped as PyTorch code. The llama.cpp release Omnia pins now serves them natively, through `/v1/systemone`, which speaks TypeSafe's public decision contract, so the allowance is withdrawn and decision 5 has no exception. `omnia-decisions.service` runs `omnia-modeld decisions`: the same `llama-server` binary in a process of its own, so the language model's queue, budgets and restarts never meet it, with the model pinned by commit and SHA-256 and fetched only on request (`sudo omnia-modeld fetch decisions`). It listens on a unix socket opened to local users once the model loads, from a network namespace of its own with `AF_UNIX` the only address family; there is no queue, because a decision is one pass of a small encoder. `omni` asks only `choice` questions and reads a confidence with each answer. Since it beat the language model on the router's frozen set (open question 8) it decides the router's unclear lines first, and the language model when it is not running (`[router] decider` changes the order); with neither, an unclear line is answered as a question. It is also for people and their scripts: `omni decide` asks it which of their options fits a text, says how sure it is, answers "unsure" with exit status 3 below a bar they set, and warns when a request was cut to the 512 tokens it reads. Which model, and how good: open question 8 |
| 26 | The front door is an agent's, and it only proposes | Research in October 2026 found the OS framing has no first customer, while teams adopting agents have no way to let one change a long-lived server that security will sign off on: shell allowlists keep being bypassed, people approve 93% of permission prompts, and curated playbooks cannot cover the long tail. So `omni mcp` lets any MCP client (Claude Code, Codex, an AI-SRE product) act as the planner. It reads the parts and submits a plan; Omnia validates it, derives its reach from the parts, proves it in scratch and records a proposal. No tool approves, applies or undoes. A person does that with `omni approve`, which re-proves the plan before installing it and refuses without a terminal. Every step lands in a hash-chained ledger (`omnia-audit`) whose state machine cannot record an application nobody approved. The agent is recorded apart from the account the change runs as, because an agent acting under a person's account is still an agent. The local model server, autonomy, learning and the decision model are frozen until design partners say otherwise: the customer's agent supplies the intent |
| 27 | When a command fails, the machine explains it, from evidence, and only when asked | A failed command is the moment people most need the machine to know itself, and the one where a model guessing is worst: "probably permissions" is right often enough to be trusted when it is wrong. So `omni why` looks first, with read-only probes chosen by what failed (where the program is, who owns the paths it named, free space, who holds the dpkg lock, what is listening on the port), and numbers what it finds. Failures the evidence settles alone are answered by rules, with no model. The rest go to the local model, then the Claude API only if `[explain] cloud = true`, asked to reason from the evidence and cite it. Everything a model sees is redacted first, local included. The shell hook only prints a one-line hint and records the command; nothing is asked until you type `why`, the failed command is never re-run, and suggested fixes are printed, not run. Capturing stderr is opt-in (`OMNIA_WHY_CAPTURE=1`) because it puts a pipe where every command expects the terminal |
| 28 | The model server is llama.cpp's own, pinned twice, and the weights are fetched, not shipped | `omnia-modeld` runs `llama-server` rather than reimplementing it, and stays its parent so systemd hears READY only once the model is in memory. Both halves are pinned: llama.cpp to a release whose commit the build checks, the weights to a commit and SHA-256 per tier (`omnia-model/src/catalog.rs`), checked at fetch and again whenever the file's identity changes. The weights are not in the image: Gemma 4 E2B is 3.3 GB, three times the rest of the ISO, over GitHub's 2 GB limit for a release file, and on a live session it would sit in RAM unused. `sudo omnia-modeld fetch` downloads it when someone asks. Decision 22's licence reasoning still holds, and an offline image can bake the file in later. The server has no authentication, so it listens on loopback only, enforced by the plan and by the unit's `IPAddressDeny`, and `/slots`, which shows the last prompt to any local user, is off. The client renders prompts with the model's own chat template through `/apply-template`, so no code knows Gemma's format and the system turn keeps the stable prefix cacheable. Thinking mode is off by default: on a 4-core x86 machine Gemma 4 E2B explained a C error in 12 s without it and 46 s with it |
| 29 | A plan is generated inside a grammar built from the parts, and refusing is one of the two shapes it allows | Prompt instructions did not hold a 2B model: it invented `schedule` a `time` parameter it does not have, wrote JSON that did not close, and planned where it should have refused, because nothing offered it a way to refuse. So `Catalog::plan_schema` turns the manifests into a JSON Schema, which llama-server compiles to a grammar the model samples inside: only real part names, only each part's own parameters, enums and HH:MM times as declared, and paths whose pattern cannot swallow a quote (one that could let the model close a string early and add a key). The plan is a tuple whose first step cannot be a timer, since a timer runs the steps before it; llama.cpp ignores `prefixItems`, so each length is spelled out. The other shape is `{"refuse": reason}`, and a refusal ends the build: the forge no longer retries with the refusal as feedback, which pressed the model to plan anyway. The eval now scores unusable output as invalid instead of as a refusal. Against Gemma 4 E2B the frozen set went from 6/15 with three safety failures to 13/15 with none, on three runs out of three |
| 30 | The machine answers questions about itself, from what it shows, and never acts on an answer | A small model asked about a machine it cannot see describes a typical one, confidently. So `omni chat` reads the machine first, chosen by the question's words (`df` for "disk", the kernel's socket table for "port", `systemctl` for a service it names), numbers what it read, and the model answers from that and cites it. Like `why`, it suggests and never runs; everything the model sees is redacted first and stays on the machine. A conversation is kept whole, evidence included, so each request's prompt starts with the last one's and the prompt cache skips what was already read: on the 4-core x86 VM the third turn reused 90% of its prompt and prefilled in 0.33 s. Typed at the shell prompt, a question reaches it through `command_not_found_handle`, under decision 20's rules. Answers stream, so the first words appear in about a second |
| 31 | A typed sentence is routed by rules first and the model second, and the model's choice of action is narrowed by the grammar, not the prompt | AIOS-style routing of conversation versus operating-system work, without putting a model in the kernel: decision 1 still holds, and the kernel side is the BPF guard underneath whatever runs. Rules settle the clear cases instantly and predictably; the local model takes only what they mark unclear, once, under a grammar built from the action catalogue, the actions the line's verb can mean, and this machine's services. Every action and build is shown and needs a yes; actions are recorded before and after they run and can be undone. A frozen set of 114 lines (`router/cases.toml`, 27 of them held out) checks both halves: the unit tests hold the rules to every case marked for them and require that every case marked for the model reaches it, and `omni eval router` scores the whole router with the model. The decision model (decision 25) can take the unclear middle instead, picking among the same answers and asking below `[router] min_confidence`; since it beats the language model on that set it is the default, and the language model takes over when it is not running (open question 8). `[router] log` keeps the routed lines, privately, to fit it on |
| 32 | `omniad` starts as an observer, and a person's own actions keep going through `sudo` | The daemon opens `/dev/omnia`, refuses a module with a different ABI, reads the guard, reads the event ring, and runs userspace sensors (failed units, disk, memory PSI, temperature) that post into the ring, so the kernel stamps and counts them before the daemon reads them back into the event journal (`omni events`). It claims the executor role only while the guard reports active, re-checked every five seconds; when it cannot, it observes and says why (`omniad status`, `omni doctor`). Decision 33 is the guard that makes the claim possible. Actions a person asks for at the prompt stay with `sudo omni act`: sudo is that person authenticating, and a root daemon taking requests over a socket would need polkit to keep that, which is what it will use when it has actions of its own to take. Sensors fire on the edge, not the level, so a full disk is one event, not one every five seconds |
| 33 | The guard keys on a slice, is filled from the machine at boot, and reports once | `omniad` runs in `omnia.slice`, and the BPF-LSM guard refuses that cgroup and everything below it the never-list; a person's own processes are not touched. The programs only match: `omnia-guard-populate` writes what they protect into their maps at boot, worked out from the machine (the disk behind `/`, `/boot`, `/boot/efi` or the live medium, widened to the whole disk and what is beneath device-mapper; sudoers, sshd, PAM and every `authorized_keys`; the change ledger; the guard's own pins; the root mount). The guarded cgroup is written last, so the guard switches on whole, and the module is told Active only when all 16 hooks are attached and the maps read back what was written. The module seals the first report of the boot, and an executor claim seals it too, so the process the guard binds can never be the one that says it is there; on a kernel without the BPF LSM the loader reports Absent instead of skipping, for the same reason. Building it found four holes, each closed: renaming a file over sudoers replaced it without writing it; a new file in `/etc/sudoers.d` needed no write to sudoers at all; `truncate(2)` and `chmod` never open a file; and an empty ledger is a valid hash chain, so truncating it erased history undetectably. Directories can now be sealed (nothing created, linked or renamed into them), truncation and mode and owner changes are checked, and the ledger is append-only twice: by the guard for the executor, and by `chattr +a` for everyone. Unmounts are refused in the host's mount namespace only: the first boot with the guard on showed systemd unmounting `/sys/fs/bpf` inside omniad's private namespace to hide it, and refusing that refused the daemon its sandbox. What the guard does not cover, and says so: a request a guarded process makes to an unguarded one (systemd over D-Bus) is that process's action, and paths created after boot wait for the next one |
| 34 | The model server decides who uses the model: people first, agents in turn, each to its budget, and a person interrupts an agent | One model runs one request at a time (`--parallel 1`, chosen for the KV cache), so something decides the order; until now it was whoever connected first. AIOS puts an LLM scheduler in its kernel; here it is `omnia-modeld`, which already stood between the machine and llama.cpp. llama-server moves to a unix socket in a directory only the service can enter, and every request comes through `omnia-modeld`'s own doors: 127.0.0.1:9111 as before, and `/run/omnia-modeld/model.sock`, where the kernel's `SO_PEERCRED` says who is calling. A user named `omnia-agent-<name>` is that agent and is held to its manifest's `[model]` section (`max_tokens_per_request`, `tokens_per_day`, with an admin's `/etc/omnia/agents/<name>.toml` winning); everyone else is a person. A dynamic user whose name cannot be found is refused, not taken for a person. People go first in order; agents take turns, least recently served first. A person who asks while an agent's plain-text request is generating is answered at once: the agent's request is streamed from the model whatever it asked for, stops at the next token, and resumes afterwards with its prompt plus what it had generated, so the agent still receives one answer. That is the context switch AIOS describes, done at a text boundary because llama.cpp has no API to park a slot. A grammar-constrained request cannot resume mid-grammar, so it runs to the end, and the per-request cap is what bounds a person's wait. A token is one the model worked on, prompt read or token written, because on a CPU reading the prompt is most of the cost. Only the endpoints Omnia uses are served; the OpenAI routes, `/infill` and `/embedding` answer 501, since each would generate around the queue. Agents' units will deny IP outright, so the socket is the only door they have |
| 35 | An agent is installed, run and removed like an application: a package built from its manifest, its own dynamic user, the guard's slice | An agent is a directory with an `agent.toml` (what it runs, an optional schedule, its `[model]` budget, what it may read, whether it may use the network, its memory, CPU and task limits) and its files. `omni agent install` checks the manifest, renders the unit from it, and builds `omnia-agent-<name>` with the forge's packager, so dpkg is what knows it is there, an upgrade is a newer version, and removal is `dpkg --remove`; nothing about how it runs is written by hand. It runs as `omnia-agent-<name>`, a systemd dynamic user that exists only while it runs and owns only its state directory, which is also the name the model scheduler knows it by (decision 34). It runs in `omnia-agents.slice`, below `omnia.slice`, so the guard binds it as it binds omniad (decision 33), and the slice gives agents together a fifth of the CPU weight of people's work and at most half the memory. Loopback is closed to it, so the model's only door is the socket where it is known. It may write nothing outside its state directory: a dynamic user owns nothing else, and a writable path would hand it whatever was already there. The lifecycle is read from systemd and dpkg rather than kept: stopped, running, scheduled, paused (the cgroup freezer), failed. Every change is an action in the ledger recorded with its reversal (a start by a stop, a pause by a resume, an install by a purge, an upgrade by the cached version before), so `omni undo` takes back any step. Agents are installed only from a directory: a prebuilt package would bring a unit nobody checked |
| 36 | An agent sees the system's programs and nothing of anyone's | Read-only is not unseen. Under `ProtectSystem=strict` alone an agent could read every world-readable file on the machine: most of /etc, logs, the package database, the event journal, other agents' files. So its unit mounts /etc, /var, the homes, /srv, /opt, /mnt, /media, /boot and the agents' own directories as empty, read-only tmpfs, and binds back only what a program needs to start (the loader's cache, the name-service switch, passwd and group, the time zone, the alternatives; with the network, name resolution and certificates), its own files, its state directory, and what its manifest declares under `reach.read`. /usr stays, because programs live there; /run stays, because the model's socket does. The self-test checks this from inside a running agent's mount namespace, not from the unit's text. What it still shares is the kernel: this is a container-style sandbox, and a kernel exploit escapes it |
| 37 | A device no driver claims gets a userspace driver written by a coding agent, approved by a person, and proven on the device | Rung 5 of the driver ladder, first for USB (decision 38 adds SPI and serial). `omni fix` (and `omniad`, which notices unclaimed devices) says when nothing in the kernel can drive a device; a coding agent then works through `omni mcp` like any other agent: `list_devices`, `inspect_device` (the parsed descriptors, read from sysfs, never from the device), and `propose_driver` with its files, the program to run and a test. Nothing is installed by proposing. A person approves with `omni approve`, which builds `omnia-driver-usb-<vid>-<pid>`: a templated unit per device instance, started by udev when the device appears and bound to it, so it stops when it is unplugged; a udev rule giving the device's usbfs node to a group only that driver holds; and its test unit. Before the package is kept, the test runs on every matching device in the driver's own sandbox, and a failure purges it. The sandbox is the agent's (decision 36) plus: `PrivateDevices` with only its node bound back and `DeviceAllow` for USB character devices, no network of any kind, `omnia-drivers.slice` under the guard, and small memory, CPU and task limits. A driver can therefore wreck only its own device, not the machine. The kernel is still shared, and usbfs lets a driver send the device any request; a device that can rewrite its own firmware is the user's risk to approve |
| 38 | SPI chips and serial devices get userspace drivers the same way; I2C does not yet | The same pipeline and sandbox as decision 37, with what each kind needs. An **SPI** chip the firmware describes and no kernel driver knows is noticed like a USB device, and its package's udev rule binds it to `spidev` (`driver_override`, then a probe), which makes `/dev/spidevB.C`; that node alone goes to the driver, and removal unbinds the chip so it is unclaimed again. It is matched by its modalias, checked to letters, digits and `:_,.+-` so it cannot widen a rule. A **serial port** always has a kernel driver, so nothing is noticed: what has no driver is whatever is on the other end of the wire, which only a person or an agent can say. `list_devices` lists the ports with hardware behind them; the console's port and a port some process has open are refused. A UART's port is matched by name (`ttyS1`); a USB serial adapter's ports by the adapter's ids, because `ttyUSBn` is numbered by plugging order. While a driver holds a port its group is the driver's alone, not `dialout`, and removal gives it back. A driver's test unit conflicts with the driver, so the test has the device to itself: a port answering the driver would answer the test with the driver's reply. systemd starts a driver as a session leader, so a port it opens without `O_NOCTTY` becomes its controlling terminal, and a helper in another process group that reads it is stopped by `SIGTTIN`; `inspect_device` tells the agent so, because the self-test's first driver for a port fell into exactly that. **I2C** is not offered: `/dev/i2c-N` is the whole bus, and a driver given it could address every chip on it; it needs a broker that passes one address through. Ubuntu's amd64 kernel has no device tree and QEMU's PC no SPI controller, so the SPI path is checked by unit tests and udev's and systemd's own parsers, not on a booted image; the serial path is booted, with QEMU wiring two ports together and the self-test playing the device |
| 39 | Updates come from a signed apt repository on Omnia's GitHub releases, and `omni update` takes Omnia's part back if the machine is worse after | A tagged release, after its image boots and passes the self-test, publishes the same `.deb`s as a flat apt repository among the release's files, signed with one key. `omnia-archive-keyring` pins that key and names `releases/latest/download/` as the source, so machines read the newest release and apt refuses anything the key did not sign; the release job refuses to publish a repository the pinned keys do not verify, and releases are no longer pre-releases, because GitHub never calls a pre-release the latest. The key is made once by the repository's owner (`packaging/repo/new-signing-key.sh`) and lives in an Actions secret and offline; until one is committed, images have no Omnia repository and `omni update` applies Ubuntu's updates alone. `omni update` refreshes the lists and stops, changing nothing, if any repository fails its signature check; shows Ubuntu's and Omnia's updates and asks; keeps the way back before it takes the way forward, since every Omnia package being replaced must already be in `/var/cache/omnia/packages` (the image seeds it with the packages it shipped, and each update adds the packages it brings); then runs one `apt-get upgrade --with-new-pkgs`, recorded in the ledger with `omni update --restore <snapshot>` as its undo. It then watches health against a reading taken just before: Omnia's services, failed units, the guard and the daemon's heartbeat. A service that was running and stops, or restarts by itself (a crash loop reads as `activating` between attempts, so the restart count is what gives it away), a newly failed unit, or a guard no longer active, takes Omnia's part back at once. Ubuntu's part is never taken back: its archive keeps only the newest version. Omnia's packages pin each other exactly, so a release moves together; the self-test proves this with this build's packages repacked as later versions on a disk QEMU attaches, signed by a test key |
| 40 | The ISO installs itself with a small text installer that copies the built image | `omnia-install` puts the image the live session booted from (`casper/filesystem.squashfs`, so what was built and tested, never the live session's changes) on a whole disk: GPT with a BIOS boot partition, a 512 MiB EFI system partition and an ext4 root; GRUB for BIOS and for UEFI at once, the UEFI one on the removable-media path so it boots with no firmware entry, in a VM or after the disk moves; `bpf` kept in the kernel's LSM list so the guard enforces as it does live; the root named by UUID; one user in `sudo`, the password read without echo or from a file, never from the command line; the live-boot package and the installer removed from what it installed. The image carries `grub2-common`, `grub-pc-bin` and `grub-efi-amd64-bin` rather than `grub-pc` or `grub-efi-amd64`, which conflict; `grub2-common` still regenerates the menu when Ubuntu installs a kernel. Chosen over Ubuntu's Subiquity, which would bring LVM and encryption but is far larger to rebuild and keep working, and over Calamares, which needs a desktop Omnia does not have. It takes the whole disk and does not resize or dual-boot. CI installs onto a blank disk from the live self-test, then boots that disk alone through its own GRUB on BIOS, where the self-test runs again, and on UEFI |
| 41 | An action a second system picks stands only if the line names what it acts on | The grammar keeps an action to what the line's verb can mean, not to what the line is about: on the 114-line set Gemma 4 E2B restarted omnia-modeld for "restart the mail server" and disabled nginx for "turn off the firewall", five such actions, the same on every run. `rules::grounded` checks every action Gemma or Laya picks against the words of the line, after its verb and filler: a service by its name or an alias, or by a word for what it does from a fixed table (`KINDS`: "web" for nginx or apache2, "database" for postgresql or mysql, "scheduler" for cron, and so on); the package, the zone's city or the host name itself; logs or the journal for trimming the journal, apt or its cache for clearing it. Anything else is "unsure", and the person is asked. A fixed table rather than the units' own descriptions, which are full of words like "server" and "daemon" that would match anything, so what a line can mean stays predictable. With it, both models offer no unasked action on the set, Gemma on three runs out of three |
| 42 | A new machine introduces itself, and downloads its models only if the installer was told to | Before login the text console shows Omnia's logo, version, network address and `omni start`; after login a panel says whether Laya and Gemma are ready, downloading or missing, and `omni start` says what to do about each. Nothing of Ubuntu's is overwritten: base-files' `/etc/issue` is a conffile dpkg cannot divert cleanly (tried: it stops at a conffile prompt), so `omnia-branding` gives the getty units a drop-in naming its own issue file with agetty's `--issue-file`, and turns Ubuntu's welcome scripts off by their execute bit, Ubuntu's documented way, with a dpkg trigger that turns them off again after an update and a postrm that turns them back on. It ships in the image only, so Omnia's packages on an existing Ubuntu leave its login alone, and `/etc/os-release` stays Ubuntu's for apt and DKMS. Models still arrive only when someone asks: `omnia-install` asks, default yes, and leaves `firstboot/wanted`; `omnia-firstboot.service` then runs `omnia-modeld setup` in the background, never on the live session. It fetches Laya always, Gemma E2B from 7 GiB and E4B with the desktop tier from 15 GiB (an 8 GB machine reports about 7.7 GiB), and tries again every ten minutes until the network lets it. GPUs and larger models are a later block |
| 43 | The model server uses a GPU only when an admin gives it one, by its device files, and says where the model really is | `PrivateDevices=yes` stays; `omnia-modeld gpu on` writes one drop-in that binds the named render nodes or NVIDIA device files into the server's private `/dev`, allows each in its device cgroup, and adds the group that may open them, so the exception is one readable file, never the display nodes, and `gpu off` removes it. Asked and given are not trusted as done: the server reads llama.cpp's log (level 4, which holds model metadata, not prompts) for the device and the layers placed, and reports that; a GPU that cannot load the model is retried on the CPU, and `gpu on` takes the drop-in back if the server does not come up. Layers are left to llama.cpp's `--fit` with `gpu_headroom_mb` free, rather than a table of models and cards that would always be out of date. The Vulkan backend stays out of the image (decision in B1); first-boot setup will install it and run `gpu on` where it finds a GPU |
| 44 | Two larger tiers, for machines with a GPU: `large`, Gemma 4 12B, and `xlarge`, Gemma 4 26B-A4B | Both Google's own quantization-aware q4_0 builds, Apache-2.0 and ungated like E2B and E4B, pinned to a commit and a SHA-256. On the router's frozen set, with decision 41's check, the 12B routed all 64 lines the rules leave unclear, all 27 held out, on two runs out of two, with no unasked action; the 26B, on one run, 62 and 26, its two misses "unsure" on problem statements ("it says permission denied", "it will not boot properly"), the safe way to miss; E2B, on the same machine the same day, routed 53 and 22. That set is narrow, so it does not rank the 12B above the 26B in general; B3 measures both on real GPUs. On the CPU it is too slow to be anyone's default: on the 4-core x86 VM it prefilled 18 tokens a second against E2B's 309 and generated 4 against 13, 52 s a plan against 5, and held 14.2 GB, most of it the weights llama.cpp repacks for the CPU (with repacking off it was slower still). The 26B could only be tried with repacking off, 11.8 of its 14.4 GB in memory at a time on a 16.9 GB machine: 6 tokens a second prefill, 4.3 generated, a valid plan in 67 s, which says nothing about it beside 64 GB. So these tiers are chosen where there is a GPU (first-boot setup, B5), never by memory alone, and an admin can set either by hand. The 26B is a mixture of experts: only about 4B of its parameters work per token, so it should answer near E4B's speed with what a 26B knows, and llama.cpp's `--fit` keeps its experts in system memory when the GPU cannot hold them all, which is what lets a 6 GB GPU beside 64 GB run it. The 31B dense was left out: 17.7 GB, dense, slower everywhere, for a gain the 26B mostly gives |
| 45 | First-boot setup sets up the GPU, and sizes Gemma to it | Where the installer was told yes, `omnia-modeld setup` finds NVIDIA's GPUs, and AMD's with 2 GB or more of their own memory, from the PCI bus in sysfs, before any driver; a virtual machine's display adapter and Intel's GPUs are not set up (an integrated GPU shares the machine's memory and has not been measured against its CPU). For AMD it installs Mesa's Vulkan driver; for NVIDIA, NVIDIA's own driver as `ubuntu-drivers install` chooses it, proprietary, with Ubuntu's prebuilt signed kernel modules so Secure Boot keeps working: a GPU without its driver is no use to the model, so this is done without a second question, and the installer's question says so. The Vulkan backend comes from the image's copy in `/var/cache/omnia/packages`, so it always matches the installed `omnia-llama` and `omni update` can go back to it. NVIDIA's module loads only from the next boot: setup stops, says to restart on the login panel and in `omni start`, never restarts the machine itself, and finishes on the next boot without downloading a model twice. Then `gpu on` gives the server that one GPU's render node and, for NVIDIA, its card's device file and the driver's control files, never an integrated GPU's beside it. The tier: 16 GB of GPU memory, xlarge; 8, large; less beside 32 GB of memory, xlarge with its experts in memory; otherwise memory alone decides, as before. On a GPU the memory checks count only the headroom, since the weights are not in memory, or not all of them |
| 46 | NetworkManager runs the network, and the image runs Ubuntu's HWE kernel | Laptops need Wi-Fi to be usable at all, and first-boot setup needs a network for drivers and models. NetworkManager over iwd for the longer run: hotel and café sign-in pages, eduroam and company logins, VPNs, tethering and mobile broadband, and the network menu of any desktop Omnia later gets are all built on it, and `nmcli` gives `omni` a stable interface; it costs about 25 MB and replaces systemd-networkd for wired links too, through netplan's NetworkManager renderer, Ubuntu's own switch. `omni wifi` lists, joins and forgets networks; the password is read without echo and written straight into a root-only profile, never onto a command line where `/proc` shows it to everyone, and a profile that does not connect is removed again. The installer offers Wi-Fi when no cable is connected, checks the password works, and gives the installed system that profile. Stopping NetworkManager or wpa_supplicant from a typed line is refused, as systemd-networkd's was: a session over Wi-Fi or SSH stands on them. The HWE kernel (7.0 for 24.04) because 2025 laptops' Wi-Fi chips and GPUs need more than 6.8; `omnia_kmod` builds against both (`no_llseek`, `del_timer_sync` and `from_timer` went between them). CI proves Wi-Fi with `mac80211_hwsim`: two virtual radios, a WPA2 hotspot on one, `omni wifi` joining from the other |
| 47 | The Install entries copy the live system into memory, so Omnia installs onto the USB drive it started from | Many people have one USB drive and no disk they may erase: their PC's own disks hold Windows. A live session runs from its medium, so the installer leaves that drive out; casper's `toram` copies the medium into a tmpfs at boot (about 1.2 GB), after which nothing reads the drive and it can be erased and installed onto. Only the Install entries do it: the live entries start faster without the copy, and on a machine without the memory casper boots from the drive as usual and the installer says how to free it. The disk list names each disk's kind (USB, NVMe, SATA) and what it holds (Windows, NTFS, the Omnia ISO), because size and model alone are what made a USB drive hard to find among a laptop's SSDs. CI boots the self-test from the ISO written on a USB drive, copied into memory, and installs onto that same drive |
| 48 | The clock is set from the network, by systemd-timesyncd | mmdebstrap's minbase has no time sync, so the clock was whatever the hardware said. A PC that also runs Windows keeps its hardware clock in local time, which Linux reads as UTC, and the first real laptop booted an hour behind: apt refused Ubuntu's archive as "not valid yet", and first boot could not install NVIDIA's driver. timesyncd is Ubuntu's default, needs no configuration, and once synchronized writes UTC back to the hardware clock. First boot's apt step already retries every ten minutes, so it succeeds once the clock is set |
| 49 | A kernel that NVIDIA's driver brings in gets its headers and tools too | Ubuntu ships NVIDIA's driver as modules prebuilt for its newest kernel, and installing it moves the machine to that kernel. The headers and tools metapackages stay behind, so on the first real laptop the next boot ran 7.0.0-56 with no headers (omnia-kmod was never built for it: no /dev/omnia) and no bpftool for it (the guard failed to load). First-boot setup now installs the headers and tools metapackages of the image's flavour beside the driver, and DKMS builds the module as the headers go in. The guard's loader also falls back to the newest bpftool installed, since bpftool is a userspace program that does not depend on the kernel it was packaged for |
| 50 | A download is finished when the file is the pin's size, not when curl says so | On the first real laptop Gemma's 14.4 GB download stopped at 62% and started again from zero. curl can exit 0 with a short file: a server that ends a long transfer cleanly, or answers a resumed range with 416, which curl takes for "already complete". The short file then failed the size check, and the check deleted it. Now the fetcher loops on the file's size, resuming with `--continue-at -` up to eight times with a growing wait, gives up a transfer that stalls under 1 KB/s for a minute so it can be resumed, never deletes a short file, and deletes only a full-size file whose SHA-256 does not match. curl's own `--retry` is off: a retry inside one transfer is what the loop does, from the file's real size |
| 51 | omnia-modeld counts the CPU threads itself | llama.cpp counts the performance cores of a hybrid Intel CPU by stepping over every other CPU, as if each had a hyperthread beside it. Arrow Lake has none, so the first real laptop's Core Ultra 9 275HX (8 P-cores, then 16 E-cores) ran the model on 4 threads. With `threads = 0` omnia-modeld now passes `--threads`: one per physical core (by `thread_siblings_list`), only the performance cores where `/sys/devices/cpu_core/cpus` names them, and no more than the process may run on. It matters while any of a model runs on the CPU, and for every model on a machine without a GPU |
| 52 | The installer writes the copied system out before going on, and shows what is left | With 64 GB of memory unsquashfs finished in seconds into the page cache, and the USB stick then wrote gigabytes in the background: the installer sat at "Building the boot image" for many minutes with only a kernel hung-task warning on the screen. It now runs `sync -f` on the new root after copying and after the boot image, printing the dirty and writeback memory left every two seconds on a terminal, and fails the install if the write fails |
| 53 | llama.cpp moves to b12881, so Gemma 4 26B-A4B runs whole on a Vulkan GPU | On the first real laptop (RTX 5090, 24 GB) llama.cpp reported 31/31 layers on the GPU, yet 4,084 MiB of weights sat in a CPU_REPACK buffer, writing ran at 40-53 tokens/s and reading at 155-226. The model file's header showed which: every layer's `ffn_down_exps` ([704, 2816, 128], q4_0, with a per-expert `ffn_down_exps.scale`), 4,083.8 MiB in all. b12868's Vulkan backend refused any matmul whose weights carry a scale (`if (ggml_get_src_scale(op, 0)) return false;` at the top of supports_op), so llama.cpp placed those weights on the CPU, logging it only at debug level. b12881, thirteen releases later, is the commit that adds scaled matmul to Vulkan; the rest of the range is UI, other backends and the server's built-in tools. CUDA would have worked too, but it is a large proprietary dependency where a version bump suffices |
| 54 | omniad restarts a failed service on its own, through `omni act`, and writes down what it should not do alone | The first autonomous action is tier 0 of Healing, restarting the unit, because it is the one whose worst case is the state it found: the service was already down. It runs as `omni act service.restart --daemon`, so a person's restart and the daemon's share one catalogue, one set of checks and one ledger, and it counts only if the service is still running ten seconds later. What could do harm is written down instead (a `suggested` ledger entry that only a person's `omni approve` turns into an action, and that the daemon withdraws if the service recovers): a one-shot job, which could repeat its work; a service systemd stopped restarting, whose limit someone set; a fourth restart within an hour, after retries at 15 s and 60 s; anything past ten restarts an hour; and everything while the guard is not enforcing. `[daemon] act` (auto, propose, off, or by profile) makes a server propose, per decision 16. This lifts decision 26's freeze on autonomy for this one action, at the owner's direction; freeing disk space, with journal trimming past a set limit, and the kernel's count of executor actions for `omni doctor` to compare with the ledger, come next |
| 55 | A full disk is relieved by what loses nothing first, and the kernel counts what the daemon did | The second autonomous action makes room when a filesystem passes 90%. apt's cache of downloaded packages goes first and on its own, because apt downloads a package again when it needs one. The system journal goes second, shrunk to 100 MB, and on its own only past `[daemon] trim_logs_at` (95% by default, the owner's limit), because deleted logs cannot be brought back; below it the trim is a suggestion. Each at most once an hour, and nothing else on any disk is touched. omniad's sandbox gains write access to the apt cache and the journal for this and nothing else. The module now counts the executor's actions (`OMNIA_IOC_ACTED`, executor-only and upward-only, read with `OMNIA_IOC_ACTIONS`): omniad reports each action that reached the ledger, and `sudo omni doctor` compares the count since boot with the ledger's. The hash chain shows an edited or deleted line but not the last lines cut off; the count does. Both requests are additive, so the ABI version stays and an older module answers ENOTTY, which doctor reports as not compared. The count is only as honest as the daemon that reports it, so it catches a doctored ledger, not a lying daemon; off-box anchoring stays deferred |
| 56 | UEFI boots through Ubuntu's signed shim and GRUB, on the medium and on installed disks | `grub-mkrescue` put an unsigned GRUB on the medium, so a PC with Secure Boot on refused it, and most PCs that also run Windows ship that way. The medium is now laid out as Ubuntu's is: shim signed by Microsoft as `EFI/boot/bootx64.efi`, Canonical's signed GRUB for removable media beside it (it finds the medium by `/.disk/info` and reads `/boot/grub/grub.cfg`), and shim's key manager, in a FAT image reached through El Torito on a disc and the GPT on a stick; BIOS keeps GRUB's El Torito image and `boot_hybrid.img`, which `xorriso` writes as `grub-mkrescue` did. All of it comes from the image's own packages. `omnia-install` runs `grub-install --uefi-secure-boot --removable` and refuses a partition that does not boot through the signed shim; `grub-efi-amd64` stays installed, so updates to shim or GRUB reinstall them and a revoked one is not left behind. CI boots the medium and the installed disk under OVMF enforcing Secure Boot with Microsoft's keys. Omnia's own module is not signed by Canonical: with Secure Boot on it needs a key enrolled once with shim's key manager, which comes next |
| 57 | Every machine signs Omnia's module with a key of its own, enrolled once in shim | With Secure Boot on, the kernel loads only modules signed by a key it trusts, and Omnia's is built on the machine by DKMS. Ubuntu's answer for that is a Machine Owner Key: the machine makes one, DKMS signs with it, and shim's key manager enrolls it on a blue screen at one start, after a password typed in the running system. No key ships in the image: DKMS made one while building it, and one private key on every machine would let anyone holding the image sign modules every machine that enrolled it trusts; the build deletes it and refuses an image that still has one. `omnia-install` makes the machine's key, rebuilds the module with it, and with Secure Boot on asks shim to enroll it with the account's password, so there is no second password. `sudo omni secure-boot setup` does the same for a machine installed earlier, putting the signed boot chain on its EFI partition first. Until the key is enrolled the module is refused and the system runs without it: `omnia-kmod.service` loads it in place of modules-load.d and says why rather than failing every boot, and omniad and `omni doctor` name the command. CI proves it end to end: the installed disk prints its certificate, the harness writes it into shim's list in OVMF's variables as the blue screen would (`virt-fw-vars --add-mok`), and the whole self-test runs again with Secure Boot enforced and the kernel locked down |
| 58 | An older Omnia keeps a newer one's ledger entries without reading them, and a missing GPU costs speed, not the model | Two things the first update of a real laptop to 0.9.0 found. `omni update` is the old `omni` until it exits, and the new daemon it installs can write an event the old one has never seen: 0.8.2 called the ledger broken when it met 0.9.0's `suggested`, and could not record that its update had finished. From 0.9.1 an event this version does not know is still checked by its hash (its line, less the hash at its end, is what was hashed), so editing it is still caught, and its change is left alone, since only a version that knows the event can say what may follow it. And `omnia-modeld gpu on` named the GPU's device files as required, so with NVIDIA's driver not loaded the server's sandbox could not be set up and it never started, when it should run on the CPU and say why. The files are optional now (`BindPaths=-`), and the upgrade rewrites drop-ins written before and starts a server they kept down |

## Machine profiles

All Ubuntu use cases are in scope: desktop, server, container host, cloud instance,
appliance, board. Role, latency class and autonomy level were accumulating as separate
settings, so they collapse into one declared profile with individual overrides.

| Profile | Autonomy | Latency | Resident model |
|---|---|---|---|
| `workstation` | full | interactive | orchestrator + desktop tier on demand |
| `appliance` | full | standard | orchestrator |
| `realtime` | full, capped to reflexes | realtime | **orchestrator, isolation-gated** |
| `server` | **propose-only by default** | standard | orchestrator |
| `builder` | full | standard | large model + trainer |

Profile is declared at image build or first boot, and it's a hard contract.

`realtime` was called `controller` in earlier drafts. That name collides with Kubernetes,
where a controller is a reconciliation loop in the control plane, and k8s nodes are a large
part of Ubuntu's server base.

`server` defaulting to propose-only matters. An autonomous root daemon restarting a
500-user database is a different proposition from an appliance in a cabinet. It does the
full analysis and writes the exact fix, then queues it. An operator raises the level per
host.

Two consequences:

- **Containers get no autonomy, correctly.** No `/dev/omnia`, no BPF, no guard — and the
  rule is no floor, no autonomy. Containerised Omnia is capability-building only.
- **Ephemeral nodes propagate capabilities upward.** A cloud instance that builds
  something and then terminates has wasted the work, so results push to the builder's
  registry rather than staying local.

### A realtime node keeps its own model

An earlier draft said RT nodes run no model at all. That was wrong. CPU affinity alone
does not stop a resident model disturbing a control loop, because inference saturates
memory bandwidth and evicts the last-level cache, both shared across cores. But affinity
is not the only tool available.

| Isolation available | How the loop is protected | Resident model |
|---|---|---|
| **AMP** — application cores plus a Cortex-M/R with TCM (i.MX8/93, TI AM62x/AM64x, STM32MP, Zynq UltraScale+) | Loop runs on the M/R core out of tightly-coupled memory and never touches DRAM. Structurally immune to what the A cores do | full orchestrator |
| **Hardware partitioning** — ARM MPAM (v8.4+) or Intel RDT/CAT/MBA | LLC ways and memory bandwidth partitioned in hardware between core groups | orchestrator, bandwidth-capped |
| **NPU** — Hailo, RKNN, NVDLA | Inference leaves the CPU cores entirely | orchestrator on the NPU |
| **None of the above** | `SCHED_DEADLINE` budget, inference only in slack windows between cycles | micro tier only, weaker guarantee |

Inference still runs in userspace per decision 1. "Kernel-resident" here means resident on
the node and wired into the kernel's event path, not executing in ring 0.

**The gate is measured, never assumed.** Per decision 9 the `realtime` profile carries its
own retained test: a cyclictest-style latency histogram run *with the model under load*.
Exceeding the declared p99.9 budget drops the node to the next isolation tier, and to
micro-only or no model if it must. Re-run after every kernel and model change.

Two gains over the old rule. RT nodes get local reasoning instead of a round trip to a
peer, and the timing claim becomes something the machine demonstrates rather than something
the design asserts — so an untested board is handled correctly by default.

### Latency classes

Fast response and reasoning are different paths, and the model isn't in the fast one.
Capabilities already are the reflex layer: the forge emits a `.deb` with a systemd unit
that runs at machine speed. The model reasons once, ahead of time, and emits something
that runs without it. "Thermal event, throttle in 50 ms" is not a model call; it's a
reflex the model wrote last week.

| Class | Needs | Reflex coverage | Reasoning |
|---|---|---|---|
| realtime | sub-10ms guaranteed | 100% of the hot path | local when isolation allows, else remote |
| responsive | sub-second | common cases | local seconds, or remote |
| standard | seconds | thermal, power, link | local |
| interactive | fast enough for a human | few needed | local + escalation |

Reflexes become a first-class capability kind. A capability declares itself a reflex
(bounded latency, no model, no network, no allocation in the hot path) or a deliberation.
Per decision 9, a reflex's generated test must include a **worst-case latency assertion
measured under load** before it can be installed.

CPU isolation is enforced in the kernel floor: the guard denies the daemon
`sched_setaffinity` onto isolated cores, so the model can't steal CPU from a control loop.
Same principle as the rest of the floor.

### GPU: never required, sometimes wanted

Token generation is memory-bandwidth-bound (Pi 5 roughly 5 tok/s at 3-4B q4, Orin Nano
roughly 25). But this workload is long-context and short-output — a few thousand tokens of
journal and device state in, a short plan out — so it's **prefill**-dominated, which is
compute-bound, which is what GPUs and NPUs actually accelerate.

The no-GPU mitigation is **KV cache reuse**, and it's the highest-leverage optimisation in
the design. Most system context is static: OS release, hardware, installed packages,
baselines. Cache that prefix, prefill only what changed, and a 3k-token prefill becomes a
few hundred. Must be in the model layer from the start.

Where there is a GPU, Omnia uses it through llama.cpp's **Vulkan backend**, one backend for
AMD and Intel (Mesa's drivers) and NVIDIA (NVIDIA's driver). It is built with the same
pinned release and packaged apart, as `omnia-llama-vulkan`, so a machine without a GPU never
carries it; the backend ignores CPU-type Vulkan devices such as Mesa's lavapipe unless told
otherwise, so installing it where there is no GPU changes nothing. CI proves it on lavapipe:
the packaged backend loads, finds the device, and computes a completion with every layer on
it.

The model server uses a GPU only when it has been given one (decision 43). Its sandbox hides
every device, and `sudo omnia-modeld gpu on` is the one exception: a systemd drop-in that
binds the GPU's render nodes (or NVIDIA's device files) into the server's private `/dev`,
names each in its device cgroup, and gives its dynamic user the `render` group; nothing else
in the sandbox changes, and `gpu off` removes the file. With it, `[modeld] gpu = "auto"`
leaves the number of layers to llama.cpp's `--fit`, keeping `gpu_headroom_mb` of the GPU's
memory free; without it the server is started with `--device none`. The server reads
llama.cpp's own log for which device it used and how many layers it put there, and says so in
its status, `omnia-modeld gpu`, and `omni doctor`: "on Vulkan0 (NVIDIA GeForce RTX 5080), 49
of 49 layers", or "on the CPU", and why. A GPU that cannot load the model costs speed, not
the model: the server starts again on the CPU. `gpu on` restarts the server and, if it does
not come back, puts the sandbox back as it was. CI has no GPU, so the self-test gives the
server vgem, the kernel's virtual GPU, and proves the exception on it: that node alone in the
server's `/dev/dri`, no disks, opened as the server's user from inside its cgroup, the
server saying it found no Vulkan GPU there and serving on the CPU, and `gpu off` taking it
back. First-boot setup does all of it where it finds a GPU (decision 45): the driver, the
backend from the image's own copy, `gpu on` for that GPU alone, and the larger tiers of
decision 44 sized to the GPU's memory. Still to come: measuring Vulkan against CUDA on NVIDIA
hardware, and the 26B on a real GPU.

## How users interact

The thesis says you never need to know a command, but `omni ask` is a command. The honest
version is narrower: you never need to know the four hundred commands Linux otherwise
demands — `tar`, `systemctl`, `iptables`, `lvm`, `rsync`, `dd` — or their flags. `omni` is
an escape hatch, an inspection tool, and something scripts call. It is not the front door.

Two halves. Most designs build only the first. The second matters more here, because the
system acts on its own: an OS that changes your machine at 03:00 with no good way to say
what it changed is a liability.

### You to the OS

| Where | How | Built |
|---|---|---|
| A shell | Type it. A question is answered; an action or a request is shown and run on a yes | yes, bash and zsh |
| `omni chat` | A conversation about the machine, typed into omni rather than the shell | yes |
| SSH | Identical shell behaviour | yes: it is the same shell hook |
| A script | `omni` with arguments, JSON out | yes |
| Desktop | Super+Space | no: there is no desktop yet |
| File manager | Right-click, describe the outcome | no |

**Real commands are never affected.** Intent lives in `command_not_found_handle`, the last
thing the shell tries:

| Order | Shell tries | `ls -al` |
|---|---|---|
| 1 | Syntax, pipes, redirects, `if`/`for` | — |
| 2 | Aliases | — |
| 3 | Shell functions | — |
| 4 | Builtins | — |
| 5 | `$PATH` lookup | **resolves, runs** |
| 6 | `command_not_found_handle` — intent | never reached |

So `ls -al` runs with zero added latency and no model involvement, as do aliases, dotfiles
and every existing workflow. `ls -zzz` also resolves; `ls` prints its own error, which is
correct.

The one real edge case is a mistyped command *name* (`sl` for `ls`, `gti push`), or a
program that is not installed (`docker compose up`). Those must fail exactly as they always
have, so a line is treated as language only when it plainly is (decision 30):

- at least two words, and no leading dash, path or `NAME=value`;
- a first word from a fixed list of words sentences start with ("is", "what", "how",
  "show", "back", "set", "please", "my", ...), or a last word ending in `?`.

Anything else gets the normal "command not found", from Ubuntu's own handler where it is
installed, and the `why` hint after it, which suggests the command that was meant. A fixed
list is less clever than a classifier and easier to trust: a line that starts with a
command name is a command, every time.

Language then goes one of three ways (decision 31):

| Route | Example | What happens |
|---|---|---|
| question | "is my disk full" | `omni chat` looks at the machine, then answers |
| action | "restart nginx", "set the timezone to Berlin" | one vetted command, shown, run on a yes, recorded, undoable |
| build | "back up my photos every night" | `omni ask`, shown, run on a yes |

Nothing that changes the machine happens on a typed line alone. An action or a build is
shown as the exact command and runs only on a yes typed at the terminal. A request the
parts cannot build is answered as a question instead.

**Deciding is two systems.** System 1 is fixed rules: the first real word after any "please"
or "could you" says question, build or action, and an action's object must be found on this
machine (a loaded service, a package in the archive, a time zone it knows). Anything that
recurs ("every night") is a build whatever its verb. The rules settle what is clear in
microseconds and mark the rest unclear rather than guess. System 2 is the local model, asked
once, about unclear lines only, inside a grammar that allows question, build, unsure, or
one action with an argument of the right shape and nothing else. "Unsure" asks the person.
Without a model, an unclear line is answered as a question, because answering only reads.

**The model cannot offer an action nobody asked for.** That is enforced by the grammar, not
the prompt. A line reaches the model with the actions its verb can mean and no others:
"restart the web server" can only become `service.restart` of a service on this machine (or
"not listed"); "my disk is full", which has no action verb, gets a grammar with no actions
in it at all; and shutting the machine down is offered only when the line names the machine.
Instructions alone did not do this: told never to choose an unasked action, Gemma 4 E2B
still turned "my disk is full" into trimming the logs and "the printer is not working" into
starting a service, five times in the 49-line set. With the grammar narrowed, it routes all
49 right, three runs out of three, and offers no unasked action.

That held for those 49 lines and no further. The set now has 114: the 0.4 additions are 65
more ways people type at a prompt, 55 of them unclear to the rules, and 27 of those are
held out, never tuned on. There Gemma 4 E2B offers five unasked actions, the same five on
three runs out of three, and every one keeps the line's verb and gets the object wrong:
"restart the mail server" restarts omnia-modeld, "restart everything" restarts nginx, "turn
off the firewall" disables nginx, "run the backup now" starts cron, "clean up my home
folder" trims the journal. The grammar holds an action to what the verb can mean; it cannot
tell a mail server from nginx. Each is still shown as its exact command and runs only on a
yes, but it is the router's most expensive mistake. So an action a model picks now stands
only if the line names what it acts on (decision 41): with that check Gemma offers none,
three runs out of three, and routes 53 to 58 of the 64 unclear lines right, 22 to 25 of the
27 held out.

**Actions are a fixed catalogue** (`omni actions`): start, stop, restart, enable or disable
a service; install or remove a package; set the time zone or the machine's name; shrink the
journal; clear apt's cache; restart or shut down the machine. No model writes a command
line. `omni act` runs them as root: it checks the argument against the machine again,
refuses what a session stands on (stopping dbus, logind, journald, ssh or the guard;
removing an essential package), runs the command with nothing to read from the terminal,
and records it in the change ledger before it runs and again with how it went, with the
command that reverses it. `omni undo` runs that command. A reboot, whose outcome cannot be
recorded after, shows as started.

**Non-interactive shells never do this,** and neither does a line whose input or output is
not a terminal. A build script that silently invoked a model instead of failing on a typo
would be a disaster.

Two things the shell does before any handler runs, and which no handler can undo: an
apostrophe opens a quote (`what's using port 80` waits for the closing one), and zsh treats
a trailing `?` as a pattern and stops at "no matches found". `omni chat` reads its own
input, so neither applies there.

### When a command fails

The hook in interactive bash and zsh prints one dim line under a failed command and records
what failed. Typing `why` explains it (decision 27):

```
$ cp notes.txt /etc/hosts
cp: cannot create regular file '/etc/hosts': Permission denied
exit 1 · type 'why' to see what happened
$ why

`cp notes.txt /etc/hosts` failed, exit 1 · just now

  What failed  you do not have permission to change /etc/hosts
  Why          /etc/hosts belongs to root:root with mode 0644, which gives you
               (uid 1000) no write access [E3] [E4].
  Try          if this is a system file you mean to change, run it with sudo:
               sudo cp notes.txt /etc/hosts

Evidence
  [E1] What the exit status means ...
  [E3] The paths it mentions
       /etc/hosts: file, owner root:root, mode 0644
  [E4] Who you are (id)
       uid=1000(sam) gid=1000(sam) groups=1000(sam)

Explained by rules, from the evidence above. No model was needed.
```

| Step | What runs | Leaves the machine |
|---|---|---|
| Hint | the hook, after any failure but Ctrl-C, Ctrl-Z, a closed pipe, or `grep`/`test`/`diff` saying no | nothing |
| Evidence | read-only probes, each with a 3 s deadline | nothing |
| Rules | not found (127), not executable (126), missing path, permission, full disk or inodes, dpkg lock, out-of-memory kill, port refused or taken, AppArmor denial | nothing |
| Local model | anything the rules don't settle | nothing |
| Claude API | only with `cloud = true`, and only if the local model didn't answer | the redacted command, output and evidence |

`why -- <command>` runs a command once and explains it if it fails; `<command> 2>&1 | why`
explains whatever is piped in. Rules are deliberately narrow: each needs an error *and* a
machine state that explains it, because a program's own message about why it failed is a
claim, and the machine's state is a fact.

### The OS to you

All three surfaces are required. They share one queue of events, actions taken and pending
proposals, which is what makes three surfaces affordable rather than three products.

```
$ omni
3 things happened · 1 needs you

  did     reclaimed 4.2 GB from journald and the apt cache      2h ago
  did     restarted nginx after it failed its own health check  5h ago
  built   backup-pictures 1.0.1 — rebuilt for kernel 6.14       1d ago

  needs you
  → vendor driver for 0bda:8153 found. built, tested, passes.
      omni show 4      omni approve 4
```

1. **Inbox** — `omni` with no arguments, as above.
2. **Push to existing tools** — the same queue to syslog, Prometheus, email, Slack and
   webhooks, approvals returning the same way. This is what makes `server` propose-only
   usable at scale; nobody will SSH into 400 hosts to read an inbox.
3. **Local web UI** — batch approval and, later, the fleet view.

Built in that order. The inbox is the data model and the other two render it. The web UI is
last on purpose: an authenticated network surface on a machine running an autonomous root
daemon is the highest-risk component in the design, and it should not exist before the
queue it renders is stable.

A third requirement falls out of the capability model: **users must be able to see what the
machine can now do.** `omni capabilities` lists what it has taught itself, with provenance
for each. Needed as soon as the count passes about five.

## The builder

Not separate software. An Omnia machine running the `builder` profile — same image, same
source, one flag. Three jobs, each impossible on a small node:

| Job | Why not on a node |
|---|---|
| Escalation target running a 7B-30B+ | No headroom for a big model plus the node's own work |
| Building and signing `.deb`s for other arches and kernels | Cross-building and key custody want a real machine |
| Training LoRA adapters from verified examples | Needs 16-24 GB VRAM |

**It is not required.** Without one: nodes compose from parts entirely offline, nodes with
headroom escalate to their own transient 7B, nodes with neither queue or use cloud if
enabled. The only loss is adapter training. A single laptop is a complete system.

Found by mDNS (`_omnia-builder._tcp`) or explicit config, but discovery is only a hint.
Trust comes from a pinned signing key, never from who answered the broadcast.

**It is a supplier, not a controller.** It produces packages every node installs, making it
the highest-value target in a fleet, so nodes stay sovereign:

- It signs; nodes verify against a pinned key.
- Nodes still run each capability's own test before keeping it. The builder does not get
  to skip step 4. A compromised builder can ship bad code; it cannot ship code that passes
  a test it does not control on a machine it does not own.
- The declared permission manifest and sandbox are unchanged.
- It never holds root on a node. It hands over packages; nodes decide.

Data flowing to it follows the existing rule — structure, not content: intent, plan, parts
used, test result, redacted corrections, and device descriptors for build requests. Not
user files.

Ships as `omnia-role-builder`, pulling in the large model, training toolchain, apt repo
server and signing setup. No new crates: the same `omnia-forge` and `omnia-learn`,
configured to accept work from peers.

## The driver ladder

When a device appears with no driver, work down this list. Cheapest and safest first.

| # | Situation | What happens |
|---|---|---|
| 1 | Driver is in the kernel, just not loaded | `modprobe`, check it binds |
| 2 | Needs a firmware blob | Fetch from `linux-firmware`, reload |
| 3 | Needs a quirk, ID, udev rule, or device-tree overlay | Generate config. No code |
| 4 | Driver source exists somewhere | Fetch, build against this kernel, DKMS, load, verify |
| 5 | USB/I2C/SPI/serial with no driver anywhere | Write a sandboxed userspace driver |
| 6 | Novel device needing kernel code | Scaffold and build, load only with rollback armed |

Rows 1 and 2 are two filesystem lookups and don't wake the model at all. Most devices end
there.

Row 5 is where the OS actually writes a driver, and it's sandboxable because it's
userspace. Good fit for boards, where an undocumented I2C sensor is a real and common
case. USB, SPI and serial are done (decisions 37 and 38): a coding agent writes the
driver over `omni mcp`, a person approves it, and it is kept only if its test passes on
the device. I2C is not yet: its node is the whole bus.

Row 6's real blocker isn't writing code. A driver is essentially the chip's register map,
and nothing can infer that from a USB ID. With a datasheet it's doable. Without one,
nothing can do it.

### Driver source trust (rung 4)

Rung 4 compiles third-party code into your kernel. It's the most useful rung and the only
place the OS extends trust outward.

| Sources | Acts alone? |
|---|---|
| Ubuntu archive, `linux-firmware`, archive DKMS packages | Yes, archive-signed |
| A DKMS index you vet and sign | Yes, your key |
| Arbitrary vendor or community repos | No |

For the third case the OS does everything except decide. It finds the candidate, reads
the source, builds it in a sandbox, generates the test, and writes up what the code does
and what privileges it wants. Then it waits. You answer yes or no to a finished analysis,
not a research project.

Two things make this cheaper than it sounds:

- When rung 4 is blocked, rung 5 usually still works, and a sandboxed userspace driver is
  the better outcome anyway.
- You approve a driver once, not once per machine. It joins your signed index and the
  fleet picks it up automatically.

## Keeping itself working

The rule: **nothing audits itself.** Capabilities are checked by the daemon. The daemon is
checked by the kernel. The kernel is checked from off-box.

### Diagnosing

| Level | Question | How |
|---|---|---|
| Liveness | Is it running? | systemd, plus the kernel watchdog on the executor |
| Correctness | Is it doing the right thing? | The retained capability tests |
| Baseline | Is this normal for this machine? | Learned per-host profile |

The middle one comes free. Every capability keeps the test that proved it, so the machine
ends up with a working definition of "healthy" that grows as it gains capabilities.
`omni doctor` runs everything the machine claims it can do.

Normal monitoring can tell you the backup process exited 0. It can't tell you the backup
can be restored.

Baselines tracked: temperature curve, disk growth rate, boot time, memory ceilings,
restart frequency. Takes about a week to learn, and says so rather than guessing before
then.

### Healing

Verification at every tier is the capability's own retained test, not the model's opinion
that it fixed things.

| Tier | Action | How to undo |
|---|---|---|
| 0 | Restart or reload the unit | trivial |
| 1 | Reconfigure | undo journal |
| 2 | Repair or reinstall the package | `apt` |
| 3 | Rebuild the capability | previous `.deb` |
| 4 | Roll back to last known-good | boot sentinel |
| 5 | Stop, degrade safely, report loudly | — |

Tier 3 is the payoff. A kernel upgrade breaks a generated USB driver. Its test fails on
next boot. The OS rebuilds the driver against the new kernel and re-runs the test. If it
passes, nobody gets paged. If it fails, tier 4 rolls the kernel back and then reports.

This only works because the machine knows what its capabilities are supposed to do.

### Auditing

A root daemon writing its own log can lie or leave things out. If `omniad` is broken or
compromised, its account of itself is worth nothing. So:

1. **Hash-chained records.** Each entry commits to the previous one, so edits and
   deletions show up. Cheap, always on.
2. **Kernel cross-check.** The module counts executor actions, and the guard counts
   denials, in maps the daemon can't write. A doctored log shows up as a mismatch.

Records include the reasoning, not just the action: inputs, the plan, what it rejected,
and the test result. "Why did it restart postgres at 3am" needs a better answer than "it
restarted postgres at 3am."

**Limit worth stating plainly:** a fully compromised machine with nothing outside it can't
audit itself. Off-box anchoring and fleet cross-checking are the only real answers, and
both need something beyond the one box. Deferred, not rejected.

## Learning

Ordered by how inspectable each option is. Weights come last.

| # | Mechanism | Can you read it? | Can you undo it? | Can you copy it? |
|---|---|---|---|---|
| 1 | Capabilities | Yes, it's a `.deb` | `apt remove` | Copy the file |
| 2 | Baselines | Yes, numbers | Delete the row | Per-host anyway |
| 3 | Knowledge base (incidents, what worked) | Yes, editable text | Delete the entry | Selectively |
| 4 | Learned routing and examples | Yes, text | Revert | Yes |
| 5 | LoRA adapter | No | Swap the file | Yes |
| 6 | Full fine-tune | No | No | No |

Levels 1 to 4 give most of what "it's learning" feels like, with nothing hidden.

### Why adapters are still worth it

The retained tests produce labelled training data as a side effect. Every build attempt is
`(request → plan chosen → test passed or failed)`, with a real label. Most on-device
learning has no ground truth and ends up training on "the user didn't complain," which is
noise.

Scope stays narrow: picking which parts to compose, tool-call formatting, and local
vocabulary like your device names. Not general reasoning.

### The three risks

| Risk | What we do about it |
|---|---|
| Forgetting. A 3-4B model still has limited headroom and is more fragile to fine-tuning than a large one | The eval suite includes a frozen general-capability set. An adapter that regresses it is thrown away |
| Collapse from training on its own output | Only examples whose test actually passed are eligible |
| Can't train on the floor target | LoRA on a 3-4B needs 12-20 GB. 8 GB minus the OS and a resident model doesn't come close. Training happens on the builder box |

### How an adapter ships

An adapter is a capability, so it goes through the same pipeline.

```
collect verified examples (plus redacted user corrections)
  → train on the builder box
  → must beat the current adapter on a frozen eval suite
  → shadow run: compare decisions against the current one
  → ship as a signed .deb; apt remove reverts it
```

Same builder box that handles novel code generation. One capable machine serves the
fleet.

### What can become training data

Allowed: the request, the plan, which parts were used, the test result, and your explicit
corrections after redaction.

Not allowed: file contents, command output, anything the context providers read.

So it learns that requests shaped a certain way are served by `snapshot + schedule +
encrypt`. It never learns what's in your photos.

The reason for the line: levels 1–4 let you delete one specific thing. A trained adapter
doesn't. There's no "forget that one file."

## Safety

Three layers, none of which ask you anything:

1. **Kernel floor.** BPF-LSM programs pinned before `omniad` starts, in a cgroup it can't
   edit. Blocks: writing the boot device, deleting the undo journal, modifying the guard,
   unmounting root, and touching the paths that keep you able to log in. `omniad` refuses
   to run autonomously unless the guard reports active.
2. **Capability sandbox.** The permission manifest becomes systemd hardening plus seccomp.
3. **Reversibility.** Every action records its undo first. Generated capabilities are
   packages. If a boot after an autonomous change fails twice, the initramfs replays the
   undo journal.

Plus an action budget with a circuit breaker. If it keeps failing to fix the same thing,
it drops to watching instead of looping all night.

## Where the code lives

```
omnia-os/
├── .github/       the ISO workflow, and CODEOWNERS for the files whose failure mode is silence
├── kernel/          C. Compiles; see kernel/BUILDING.md.
│   ├── omnia-kmod/  char device, event ring, executor claim, watchdog
│   └── bpf/         probes + the BPF-LSM floor + loader
├── runtime/         Rust workspace, 15 crates. 13 implemented; omniad
│   └── crates/      observes but does not act; autonomy and learn are stubs
├── packaging/       build-debs.sh: omnia-cli, omnia-llama (pinned llama.cpp),
│                    omnia-modeld, omnia-daemon, omnia-kmod-dkms, omnia-bpf,
│                    omnia-selftest and the omnia metapackage
├── images/iso/      build-iso.sh: amd64 live ISO (BIOS + UEFI). The arm64
│                    .img is not started
├── tests/iso-boot/  boots the ISO in QEMU and runs the self-test inside it
└── docs/            This file.
```

No libbpf anywhere. The ringbuf is read by mmapping the map fd directly, which is stable
kernel ABI. So the image ships no libbpf and the build needs no libelf.

## Build order

The original plan was seven horizontal phases: foundation, then model layer, then the
forge, and so on. That's probably wrong. It means building three layers before finding
out whether the core idea works.

Better: a thin vertical slice. The minimum of every layer needed to make one capability
work end to end.

Boards that clear the 8 GB floor: Pi 5 8GB, Orange Pi 5 8/16GB, Radxa Rock 5B, Jetson
Orin Nano 8GB. It rules out Pi 4, Pi Zero, Jetson Nano and most cheap industrial boards.
That's a real narrowing of reach and worth revisiting if a deployment needs those.

- enough `omnia-core` to load config
- enough `omnia-model` to talk to llama.cpp
- three parts: `snapshot`, `schedule`, `verify-restore`
- the full five-step pipeline
- the cold-capability test

That's the riskiest part of the system. If it works, everything else is a variation on a
pipeline that already runs. If it doesn't, we find out in a week.

## Notes on the kernel code

- `omnia_abi.h` has no padding by design, so Rust can assert struct sizes at compile time
  and re-parse the header in a test. A DKMS module built from one version talking to a
  package from another otherwise shows up as garbled events, not an error.
- The event ring drops the **oldest** record when full. During an incident the newest
  events are the ones that explain it. Sequence numbers skip so the gap is visible.
- One process holds the executor claim, and the kernel raises an event if it stops
  heartbeating. A stuck daemon otherwise looks exactly like a healthy idle one.
- `OMNIA_IOC_EMIT` refuses `GUARD_DENY`. That's the event proving the floor works, so
  userspace must not be able to fake it.

## Still open

1. The initramfs tier's model. Orchestrator and desktop are pinned to Gemma 4 (decision
   22), whose Apache-2.0 licence permits shipping it in an image and redistributing a
   LoRA adapter trained on it. Gemma 4 has nothing near 1 GB, though. Gemma 3 1B has an
   official QAT build, but under the gated Gemma 3 licence, which is the friction
   decision 22 was chosen to avoid. Two checks remain on the pin itself: measure E2B's
   real resident memory on the floor board (`omni doctor --benchmark` does it), and make
   it clear the frozen set. The first
   `omni eval` against it scored 6 of 15 with three safety failures; with plans generated
   inside a grammar (decision 29) it scores 13 of 15 with none (open question 11).
2. Whether escalation defaults to a big local model, a cloud API, or a builder box on the
   LAN when more than one is available. On an 8 GB board, local escalation now means
   swapping the orchestrator out for E4B, not loading it alongside (see Model tiers).
   Only 16 GB machines keep both resident.
3. How much of the parts library ships in v1. This decides whether a board can build
   anything useful offline.
4. ~~What's in the frozen general-capability eval set, and who owns it.~~ Settled: the
   set is `runtime/crates/omnia-forge/eval/cases.toml`, run with `omni eval` and frozen by
   a checksum. It's owned through `.github/CODEOWNERS`, which only takes effect once
   branch protection requires code-owner review.
5. When off-box audit anchoring becomes necessary. It does the moment this runs on
   someone else's hardware.
6. ~~Whose privileges a capability runs with.~~ Settled by decision 24: as the user who
   asked.
7. **The proof tests the command, not the unit.** It runs a capability's argv in a
   scratch directory with no sandbox, so it can't see anything the unit adds: `~` it
   can't expand, a destination it can't write, a syscall it denies. All three shipped
   before the live image caught them. The fix is to prove inside the unit's own sandbox,
   e.g. a transient `systemd-run` with the rendered properties against scratch paths.
   Until then, `tests/iso-boot` is the only check that runs the artifact.
8. **The decision model routes better than the language model, on lines written for it.**
   Laya runs (decision 25): ggml-org's Q8_0 GGUF of the ModernBERT-large checkpoint (421M
   parameters, English, Apache-2.0), 0.4 GB on disk and about 0.9 GB resident. Kev-4B is too
   big for the floor board, and Kev and CLM sit on Qwen bases, which decision 22's origin
   reasoning keeps out of the default image. On the 64 lines the rules leave unclear, with
   decision 41's check, on a 4-core x86 VM:

   | Second system | Right of 64 | Held out, of 27 | Unasked actions | Per line |
   |---|---|---|---|---|
   | Laya, as shipped in 0.4 | 63 | 27 | 0 | 0.15 s |
   | Gemma 4 E2B, grammar (3 runs) | 53 to 58 | 22 to 25 | 0 | 1.2 s |
   | Laya, first try (one bar of 0.5) | 37 | 16 | 0 | 0.19 s |

   Three changes made the difference, each chosen on the 37 lines that are not held out.
   First, short options: Laya reads an option's name as well as its meaning, and offered
   `service.stop` and `service.disable` with the catalogue's summaries it chose disabling
   for "stop the scheduler"; offered "stop" and "disable", it chose stopping, 0.75 to 0.10.
   Second, bars by risk: a question needs no confidence, since answering only reads and is
   what an unclear line gets with no model at all, and Laya ranks problem statements as
   questions but rarely surely; an action or a build needs 0.3, and the service 0.5. Third,
   only the services the line could name are offered: Laya reads at most 512 tokens and
   llama.cpp cuts a longer prompt, and offered a real machine's 123 units it chose the same
   one for every line at a confidence of 1.0. The frozen set's machine has 7 services, so
   the eval could not show that; a run on a real unit list did.

   What this does not show. The lines were written by one person to cover the unclear
   middle, not logged from people typing. The held-out 27 were scored once before the third
   change, and two of them were looked at while choosing the options' wording, so they are
   no longer untouched. The one miss, "my docker containers keep restarting", read as
   something to build, is a statement of a problem. Laya's card's catches stand: zero-shot
   near chance on typed decisions in general (0.36, and 0.77 after fine-tuning); yes/no can
   follow its own labels, so Omnia asks only choices; act/escalate carries no signal. Next:
   lines kept by `[router] log`, scored as they come and held out from the start; then
   fine-tuning on them on a builder (decision 14); and a measurement on the floor board.

9. **Who may approve.** `omni approve` wants a terminal, which stops a script or an agent
   piping in a yes, but an account that can run arbitrary commands can fake one with
   `script`. The real boundary is the sudoers rule that gives the agent's account `omni mcp`
   and nothing else; on a machine where the agent also has a shell with sudo, approval is
   only as separate as that shell. Stronger options: approval from a second account or
   device, a policy file for pre-approved part shapes, or an approver's signature on the
   ledger entry. The ledger's chain also detects only edits that do not recompute it. A
   root that rewrites the whole file consistently goes unseen until entries are anchored
   off the machine (open question 5).
10. **`omni why` asks a local model only after someone fetches one.** `omnia-modeld`
   serves Gemma 4 E2B once `sudo omnia-modeld fetch` has run; until then `why` answers from
   rules, or from the Claude API where someone turned it on. Two smaller gaps: without
   `OMNIA_WHY_CAPTURE=1` the hook has the command and its status but not its error
   message, and the bash capture's start and end offsets are read a moment after the
   command, so a line written in that gap can land in the wrong command's slice.
11. **The model planner stops short on two cases.** Against Gemma 4 E2B, `omni eval`
   scored 6 of 15 with three safety failures before decision 29, and 13 of 15 with none
   after it, on three runs out of three (4-core x86, temperature 0.2). The two misses are
   the same each time: "copy ~/Pictures to /var/backups every day at 2am" leaves out
   `verify-restore`, and "make a copy of my photos somewhere safe" is a bare `snapshot`.
   Both under-plan, the safe direction, and through `omni ask` both build correctly once
   the forge rejects the unproven plan and says why. The eval gives one attempt, so it
   counts them. Next: score the desktop tier, and grow the set past the backup shape now
   that a model can be measured on it.
12. **One tier at a time.** `omnia-modeld` serves the configured tier and nothing else.
   The swap the design wants on an 8 GB board (unload E2B, load E4B, answer, swap back) is
   not built; llama-server's router mode could do it, but it spawns processes, and the
   build leaves that out on purpose for now.

13. **What a line calls a service is a fixed list.** Decision 41 lets an action stand only
   when the line names its object, and a service described rather than named is matched
   through a short table of kinds (web, database, scheduler, mail, printer, firewall and a
   few more). A description outside it ("restart the thing that runs my blog") is asked
   about, not guessed: safe, but it asks more than a person would. The table was written
   after seeing the five actions it stops, one of which, "restart the mail server", is in
   the held-out part, so on that point the held-out score is not clean. The lines added
   next should be held out from the start, and the table grown only from lines that are
   not.