# Using Omnia

This guide starts where [INSTALL.md](INSTALL.md) ends: Omnia is running, from the live ISO
or installed on a disk, and you are at its login prompt.

1. [First setup](#1-first-setup)
   1. [First login and `omni start`](#11-first-login-and-omni-start)
   2. [Get online](#12-get-online)
   3. [The models](#13-the-models)
   4. [Check the machine](#14-check-the-machine)
   5. [Keep it up to date](#15-keep-it-up-to-date)
2. [Talking to your machine](#2-talking-to-your-machine)
   1. [Sentences at the prompt](#21-sentences-at-the-prompt)
   2. [`omni chat`](#22-omni-chat)
   3. [How answers work](#23-how-answers-work)
   4. [Rules of thumb](#24-rules-of-thumb)
3. [Everyday workflows](#3-everyday-workflows)
   1. [A command failed: `why`](#31-a-command-failed-why)
   2. [Do something once](#32-do-something-once)
   3. [Teach the machine a lasting capability](#33-teach-the-machine-a-lasting-capability)
   4. [The inbox, and what Omnia fixes on its own](#34-the-inbox-and-what-omnia-fixes-on-its-own)
   5. [A device with no driver](#35-a-device-with-no-driver)
   6. [Use the GPU](#36-use-the-gpu)
   7. [Sort text with Laya](#37-sort-text-with-laya)
   8. [Run an agent as an app](#38-run-an-agent-as-an-app)
   9. [Let an AI agent propose changes over MCP](#39-let-an-ai-agent-propose-changes-over-mcp)
   10. [Take an update back](#310-take-an-update-back)
4. [Command reference](#4-command-reference)
5. [Where things live](#5-where-things-live)
6. [When something goes wrong](#6-when-something-goes-wrong)

Every command has a manual page with the details: `man omni`, `man omnia-modeld`,
`man omnia-install`, `man omniad`.

## 1. First setup

### 1.1 First login and `omni start`

The login screen shows Omnia's logo, its version, the machine's network address, and where
to start. Log in:

- **Installed:** as the user you created in the installer.
- **Live:** as **`omnia`**, which has no password.

Both can use `sudo`. Then run:

```
omni start
```

It says what Omnia is, what to try first, and where its two models stand:

- **Laya**, the decision engine (0.4 GB). It routes what you type at the prompt, fast.
- **Gemma**, the language model. It answers questions, explains failures and writes plans.

Each is shown as ready, stopped, downloading (with how far), or not downloaded, with the
command that fixes it. While first-boot setup runs, `omni start` shows what it is doing.
A short version of the same panel appears after every login.

### 1.2 Get online

A network cable works at once. For Wi-Fi:

```
omni wifi                          # the network you're on, and the networks in range
sudo omni wifi connect NAME        # join one; it asks for the password
sudo omni wifi connect NAME --hidden   # a network that does not announce its name
sudo omni wifi forget NAME         # leave it and delete its password
```

The password is asked for without echo, and never taken on the command line. It is kept in
a file only root can read, and the machine joins that network on every boot after. If you
joined Wi-Fi in the installer, the installed system already has it.

### 1.3 The models

**On an installed system**, if you said yes to the installer's question, the first boot
sets everything up in the background once the network is up:

1. **Laya**, always.
2. **The GPU**, if there is an NVIDIA one, or an AMD one with memory of its own. For NVIDIA
   this installs NVIDIA's own driver, which loads only after a restart: `omni start` then
   says **restart**, and setup finishes on the next boot. It never restarts the machine
   itself.
3. **Gemma**, sized to the machine:

| The machine has | Gemma it gets | Download |
|---|---|---|
| A GPU with 16 GB or more | Gemma 4 26B-A4B (`xlarge`) | 14.4 GB |
| A GPU with 8 GB or more | Gemma 4 12B (`large`) | 7.0 GB |
| A smaller GPU, with 32 GB of memory | Gemma 4 26B-A4B, its experts kept in memory | 14.4 GB |
| No GPU, 16 GB of memory | Gemma 4 E4B (`desktop`) | 5.2 GB |
| No GPU, 8 GB of memory | Gemma 4 E2B (`orchestrator`) | 3.3 GB |

Watch it with `omni start`. A download that fails is tried again ten minutes later.

**If you said no, or on the live session**, do it yourself when you're ready:

```
sudo omnia-modeld setup              # all of the above, as the first boot does
sudo omnia-modeld fetch decisions    # or only Laya
sudo omnia-modeld fetch              # or only Gemma, the tier in the config
sudo omnia-modeld fetch desktop      # or a tier by name
```

Every model is pinned to one file and checked against its SHA-256 before it is used. They
need network access to `huggingface.co`, and no account. On the live session they are lost
at the next restart, with everything else.

### 1.4 Check the machine

```
omni doctor                 # re-run every test this machine relies on
omni doctor --offline       # the same, without the model
omni doctor --benchmark     # how fast the model is here
```

`--benchmark` measures how fast the model reads a prompt and writes an answer, how long a
real plan takes, and how much memory it holds. It changes nothing.

### 1.5 Keep it up to date

```
omni update --check         # what would change
sudo omni update            # Ubuntu's updates and Omnia's own, then a health check
```

Omnia's updates come from its newest GitHub release, signed with a key the system already
trusts; anything unsigned is refused. Afterwards `omni update` checks that Omnia's
services, the guard and the daemon are as healthy as before, and if not, puts Omnia's
packages back as they were. See [3.10](#310-take-an-update-back) to take one back later.

## 2. Talking to your machine

There are two ways in: type a sentence straight at the shell prompt, or open `omni chat`.
Both need Gemma to be ready for answers in words (`omni start` says).

### 2.1 Sentences at the prompt

In bash or zsh, type what you want as a sentence. Real commands are untouched: only a line
that is not a command, and reads like a sentence, is picked up. What happens depends on
what you asked:

| You type | It is | What happens |
|---|---|---|
| `is my disk full` | a question | It looks at the machine, then answers, citing what it found |
| `please install htop` | an action | It shows the exact command and runs it only if you say yes |
| `back up my documents every night` | something lasting | It shows the `omni ask` command that would build it, and builds only on a yes |
| `ls -al` | a command | Runs as always |
| `sl` | a typo | "command not found", as always |

```
$ is my disk full
Looked at [E1] overview (/proc) · [E2] free space per filesystem (df -h) · [E3] disks and partitions (lsblk)

No, your main filesystem is not full. The root filesystem is 24% full [E1]. However, the
filesystem mounted at /opt/claude-code is 94% full [E2].
```

A line counts as a sentence when it has two or more words and starts with a word such as
*is*, *what*, *how*, *show*, *set* or *please*, or ends in `?`. Clear cases are decided by
fixed rules; Laya decides the rest, and when it isn't sure, it asks you.

### 2.2 `omni chat`

For a conversation, with follow-up questions:

```
$ omni chat
Ask about this machine: disk, memory, what is running, ports, services, packages,
logs. (the model's name) answers, on this machine; nothing you type leaves it.
It looks before it answers, and it never runs anything. Type exit or press Ctrl-D to leave.

› what is using the most memory
Looked at [E1] overview (/proc) · [E2] memory (/proc/meminfo) · [E3] programs using the most memory (/proc)
...
› and is it still growing
...
› exit
```

- **Leave** with `exit`, `quit`, `bye` or **Ctrl+D**.
- **Follow-ups** work: it remembers the conversation until you leave.
- **Anything can be typed**, apostrophes and question marks included, because it is read by
  `omni`, not by the shell.

For one answer without the conversation:

```
omni chat what is listening on port 22
omni chat --json is my disk full      # the evidence and the answer, as JSON
```

### 2.3 How answers work

- **It looks before it answers.** Each question has the machine examined with read-only
  checks chosen by its words: `df` for disks, `/proc` for memory and processes, the
  kernel's socket table for ports, `systemctl` for services, and so on.
- **It cites what it found.** The findings are numbered **[E1]**, **[E2]**…, and the
  answer points to them, so you can check it.
- **It never runs anything on its own.** In `omni chat` it only suggests commands. At the
  prompt, an action runs only after you see the exact command and type yes.
- **Nothing leaves the machine.** The model runs locally, and secrets are removed from
  everything it sees. `why` can be told to ask the Claude API as well, but only if you turn
  that on (`cloud = true` under `[explain]`).
- **Without a model**, it still shows what it looked at.

### 2.4 Rules of thumb

- **Leave out apostrophes at the shell prompt** (`whats`, not `what's`): an apostrophe
  opens a quote. If the prompt turns into `>`, press **Ctrl+C**. In `omni chat` there is no
  such problem.
- **A line that starts with a command's name runs that command.** `show me the logs` is a
  sentence, but `top processes` runs `top`. Start with *is*, *what*, *how* or *show*, or use
  `omni chat`.
- **zsh treats a trailing `?` as a pattern.** Leave it off, or use `omni chat`.
- **Scripts are never affected.** Sentences are picked up only in an interactive shell at a
  terminal, so a typo in a script still fails the way it should.
- **To turn it off**, set `OMNIA_INTENT=0`.

## 3. Everyday workflows

### 3.1 A command failed: `why`

After a command fails, a dim line appears under it. Type `why`:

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

It looks first: where the program is, who owns the paths it named, whether the disk is
full, what holds the apt lock, what is listening on the port. When that settles it, rules
answer with no model at all. The failed command is never run again, and nothing it
suggests is run.

```
why -- make                   # run a command, and explain it if it fails
make 2>&1 | why               # explain whatever you pipe in
why --no-model                # evidence and rules only
```

### 3.2 Do something once

An action is a one-off change from a fixed list: start, stop, restart, enable or disable a
service; install or remove a package; set the time zone or the machine's name; trim the
logs; clean the package cache; restart or shut down.

Ask for one in a sentence (`restart nginx`, `set the timezone to Berlin`), or directly:

```
omni actions                          # what you can ask for, and what was done
sudo omni act service.restart nginx   # one action, by name
sudo omni undo ACTION-ID              # take one back
```

It shows the command and asks first. The argument is checked against the machine, and
things your session depends on (dbus, ssh, the network) are refused. Every action is
recorded with the command that reverses it; the id is printed when it runs.

### 3.3 Teach the machine a lasting capability

When the machine can't do something yet, ask for it, and it builds a tool for it:

```
sudo omni ask "back up my photos every night"
```

It plans from a library of vetted parts, tests the result (for a backup: a file must
restore byte for byte), and only then packages and installs it. What the capability may
touch comes from its parts, never from the model. Asking for something the machine already
has builds nothing.

```
omni capabilities                     # what this machine has taught itself
omni show NAME                        # one: its plan, what it can reach, what its test proved
omni parts                            # every part a plan may use
sudo apt remove omnia-cap-NAME        # remove one
```

To try it without a model, add `--planner=stub`, which understands backup requests only.

### 3.4 The inbox, and what Omnia fixes on its own

```
omni                                  # what happened, and what needs a decision
omni events                           # what the daemon saw: failed units, full disks, heat
```

When a service fails, Omnia's daemon restarts it, checks that it is still running ten
seconds later, and records it. `omni` shows it under **did**:

```
1 thing happened · 1 needs you

  needs you postgresql.service failed again after Omnia restarted it 3 times in the last hour, so Omnia stopped trying
            sudo omni approve ch-7f2a0c41d2 to restart postgresql.service  ·  sudo omni reject ch-7f2a0c41d2
            why it failed: journalctl -u postgresql.service -n 50
  did       restarted nginx.service (nginx.service failed)   12m ago
```

When a disk passes 90%, it clears apt's cache of downloaded packages, which loses nothing:
apt downloads a package again when it needs it. If the disk is still full, it shrinks the
system journal to 100 MB, but on its own only past 95%, because deleted logs cannot be
brought back; below that, the trim waits under **needs you**. Nothing else on any disk is
touched.

It does not restart a service on its own when restarting could do harm. It writes the
restart down under **needs you** instead, with the reason:

- a job that runs once, which could repeat what it already did;
- a service systemd itself stopped restarting because it failed too often;
- a service it already restarted three times this hour;
- anything after ten restarts in an hour, when something larger is wrong;
- everything while the guard is not enforcing, and everything on a server.

`sudo omni approve ID` checks it again, shows the command and runs it on your yes.
`sudo omni reject ID` declines it. If the service comes back by itself, the item goes away.

To change what it does, set `act` under `[daemon]` in `/etc/omnia/config.toml`:

```toml
[daemon]
act = "propose"     # write fixes down; "auto" fixes them; "off" only watches
trim_logs_at = 98   # shrink logs on its own only past 98% full; 100 never
```

The default, `"profile"`, proposes on a `server` and fixes everywhere else. Everything it did
is in the change ledger: `omni actions` lists it, and `man omniad` has the details. The kernel
counts the daemon's actions too, where the daemon cannot lower the count, and
`sudo omni doctor` checks the ledger against it.

### 3.5 A device with no driver

```
omni devices                          # the hardware, and whether the kernel drives it
omni fix NAME --dry-run               # what would be tried
sudo omni fix NAME                    # work down the ladder, from modprobe upward
```

For a USB device or SPI chip that nothing in the kernel can drive, `omni fix`
can hand it to a coding agent, which writes a sandboxed userspace driver through
`omni mcp`. You approve it with `sudo omni approve ID`, and it is kept only if its test
passes on the device.

### 3.6 Use the GPU

First-boot setup does this on its own. To look or change it:

```
omnia-modeld gpu                      # the backend, the GPUs found, and where the model runs
sudo omnia-modeld gpu on              # give the model server this machine's GPU
sudo omnia-modeld gpu off             # back to the CPU
```

`omnia-modeld gpu` says, in the server's own words, which GPU the model is on and how many
of its layers, or that it is on the CPU and why. If the server doesn't come back up after
`gpu on`, it is put back as it was.

### 3.7 Sort text with Laya

Laya picks which of your options fits a text, and says how sure it is:

```
$ omni decide "the package never arrived" --choose billing,shipping,technical
shipping	0.97

$ journalctl -p err -n 50 -o cat | omni decide --each-line --choose disk,network,memory
```

Below `--min-confidence` it answers `unsure` and exits 3, so a script can ask a person. It
reads 512 tokens at most. Short, distinct option names work best. Try it on your own
examples before trusting it.

### 3.8 Run an agent as an app

An agent is a directory with an `agent.toml` and the files it runs. One ships as an
example:

```
sudo omni agent install /usr/share/omnia/examples/agents/hello --start
omni agent list                       # version, state, model tokens today
sudo omni agent pause hello           # freeze it; resume thaws it
omni agent logs hello
sudo omni agent budget hello 10000    # its model tokens a day
sudo omni agent remove hello
```

It runs as its own user with no privileges, sees none of anyone's files, and stays within
the memory, CPU and model budget its manifest declares. You are always served by the model
before any agent. Copy the example to write your own; `man omni` (AGENTS AS APPLICATIONS)
has the manifest.

### 3.9 Let an AI agent propose changes over MCP

Claude Code, Codex or another agent connects to `omni mcp` and can propose changes built
from the vetted parts. It can never change the machine: a person decides.

1. Give the agent's account one sudo rule, and nothing else:
   ```
   # /etc/sudoers.d/omnia-agent
   agent ALL=(root) NOPASSWD: /usr/bin/omni mcp
   ```
2. Point the agent at it:
   ```json
   { "mcpServers": { "omnia": { "command": "ssh", "args": ["agent@server", "sudo", "-n", "omni", "mcp"] } } }
   ```
3. Decide its proposals:
   ```
   omni changes                       # every proposal and where it stands
   omni changes ID                    # one, in full
   sudo omni approve ID               # re-check it, build it, install it
   sudo omni reject ID "reason"       # close it, changing nothing
   sudo omni undo ID                  # remove it again
   ```

Every step is recorded in a hash-chained ledger; an edited or deleted entry is reported.
`omni approve` needs a terminal, so a script piping in a yes is refused.

### 3.10 Take an update back

`sudo omni update` records what it changed. To take Omnia's part of an update back later:

```
omni actions                          # find the update's id
sudo omni undo ID                     # put Omnia's packages back as they were
```

Ubuntu's own updates are never taken back.

## 4. Command reference

**`omni`.** "sudo" marks what needs root.

| Command | What it does |
|---|---|
| `omni start` | What Omnia is, what to try, and where its models stand |
| `omni` | The inbox: what Omnia fixed, and what needs a decision |
| `omni chat` | A conversation about this machine |
| `omni chat QUESTION` | One answer (`--json` for JSON) |
| `omni wifi` | The network, and Wi-Fi networks in range |
| `sudo omni wifi connect NAME` | Join a Wi-Fi network (`--hidden` for a hidden one) |
| `sudo omni wifi forget NAME` | Leave it and delete its password |
| `why` | Explain the last command that failed |
| `why -- COMMAND` | Run a command, and explain it if it fails |
| `omni actions` | The actions you can ask for, and the ones done |
| `sudo omni act ACTION [ARG]` | Run one action |
| `sudo omni ask "..."` | Build a capability |
| `omni capabilities` | What the machine has taught itself |
| `omni show NAME` | One capability in full |
| `omni parts` | The vetted parts plans are built from |
| `omni devices` | Hardware, and whether it has a driver |
| `sudo omni fix NAME` | Find or build a driver for a device (`--dry-run` first) |
| `omni doctor` | Re-run every test (`--offline` without the model) |
| `omni doctor --benchmark` | Measure the model on this machine |
| `omni update --check` | What an update would change |
| `sudo omni update` | Update Ubuntu and Omnia, then check health |
| `omni events` | What the daemon has seen |
| `omni secure-boot` | Whether Secure Boot is on, and Omnia's module key enrolled |
| `sudo omni secure-boot setup` | What an older install needs to boot with Secure Boot on, once |
| `omni decide TEXT --choose a,b,c` | Ask Laya which option fits |
| `omni eval router` | Score the router on its test set (`--decider model\|decisions`) |
| `omni changes [ID]` | Agents' proposals and the change ledger |
| `sudo omni approve ID` | Approve and apply a proposal, or run a fix the daemon wrote down |
| `sudo omni reject ID [REASON]` | Close a proposal or decline a fix, changing nothing |
| `sudo omni undo ID` | Take back a change, an action or an update |
| `omni agent ...` | Install, list, start, stop, pause, resume, budget or remove agents |
| `omni mcp` | Serve an AI agent over MCP (run through sudo, by the agent) |

**`omnia-modeld`**, the model server:

| Command | What it does |
|---|---|
| `sudo omnia-modeld setup` | Laya, the GPU and Gemma, sized to the machine |
| `sudo omnia-modeld fetch [TIER]` | Download Gemma: `orchestrator`, `desktop`, `large` or `xlarge` |
| `sudo omnia-modeld fetch decisions` | Download Laya |
| `omnia-modeld check` | What the server would run, or why it would not |
| `omnia-modeld queue` | Who has the model, and who is waiting |
| `omnia-modeld gpu` | Where the model runs |
| `sudo omnia-modeld gpu on` / `off` | Give the server the GPU, or take it away |

**`omnia-install`**, from the live session:

| Command | What it does |
|---|---|
| `sudo omnia-install` | Install Omnia onto a disk; it asks for everything |
| `omnia-install --list-disks` | The disks it would offer, changing nothing |

## 5. Where things live

| What | Where |
|---|---|
| Settings | `/etc/omnia/config.toml`, and drop-ins in `/etc/omnia/config.d/` |
| Downloaded models | `/var/lib/omnia/models/` |
| The change ledger | `/var/lib/omnia/changes.jsonl` (append-only) |
| What the daemon saw | `/var/lib/omnia/events.jsonl` |
| First-boot setup's progress | `/var/lib/omnia/firstboot/state` |
| Omnia's packages, kept for undo | `/var/cache/omnia/packages/` |
| Wi-Fi passwords | `/etc/NetworkManager/system-connections/` (root only) |
| Agents' own settings | `/etc/omnia/agents/NAME.toml` |

Logs are in the journal, one unit each:

```
journalctl -b -u omnia-modeld         # Gemma's server
journalctl -b -u omnia-decisions      # Laya's server
journalctl -b -u omnia-firstboot      # first-boot setup
journalctl -b -u omniad               # the daemon
journalctl -b -u omnia-guard          # the guard
```

After changing a setting, restart that service, for example
`sudo systemctl restart omnia-modeld`.

## 6. When something goes wrong

| Symptom | What to do |
|---|---|
| `omni doctor` says Secure Boot refused Omnia's module | This machine's key for it isn't enrolled. `sudo omni secure-boot setup`, restart, choose **Enroll MOK** on the blue screen and type the password. Until then Omnia runs but fixes nothing on its own |
| A sentence says "command not found" | It starts with a command's name, or isn't two or more words. Start it with *is*, *what*, *how* or *show*, or use `omni chat` |
| The prompt shows `>` after a question | An apostrophe opened a quote. Press Ctrl+C and type it without the apostrophe |
| "omnia-modeld is not answering" | Gemma isn't downloaded or isn't running. `omni start` says which, and the command that fixes it |
| First-boot setup says a Release file "is not valid yet" | The clock is wrong, which happens on a PC that also runs Windows. Omnia 0.8.1 and earlier have no time sync: run `sudo apt-get -o Acquire::Check-Date=false update`, then `sudo apt-get install -y systemd-timesyncd`, then `sudo systemctl restart omnia-firstboot`. `timedatectl` should say *System clock synchronized: yes* |
| `omnia-guard` fails after NVIDIA's driver was installed, with "bpftool not found for kernel" | The driver brought in a newer kernel without its headers and tools (Omnia 0.8.1 and earlier). Run `sudo apt-get install -y linux-headers-generic-hwe-24.04 linux-tools-generic-hwe-24.04`, then restart. `systemctl status omnia-guard` should say active |
| `omni start` says restart | NVIDIA's driver was installed. Restart, and setup finishes |
| A model download stopped | It resumes by itself, up to eight times, then tries again every ten minutes from where it stopped. `journalctl -b -u omnia-firstboot` says why; `sudo omnia-modeld setup` tries now. On Omnia 0.8.1 and earlier a download cut off cleanly could start again from zero |
| `omnia-modeld fetch` says there isn't enough memory | The tier is too big for this machine. Fetch a smaller one, such as `orchestrator` |
| The model is slow | `omnia-modeld gpu` says whether it is on the GPU. `omni doctor --benchmark` measures it |
| `omni doctor --benchmark` says the context is too small | Raise `context` under `[modeld]` to 2048 or more, then `sudo systemctl restart omnia-modeld` |
| An agent's requests get HTTP 429 | It used its model tokens for the day; they start again at 00:00 UTC. `sudo omni agent budget NAME TOKENS` raises them |
| No network | `omni wifi` says what the machine has and what is in range |

Problems with installing or booting are in [INSTALL.md](INSTALL.md#when-something-goes-wrong).
