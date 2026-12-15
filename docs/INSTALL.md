# Installing and trying Omnia

Omnia is alpha. Today there are three ways to run it:

| | What you get | Keeps anything across a reboot? |
|---|---|---|
| **The live ISO** (amd64) | Ubuntu 24.04 with Omnia, booted from the image, at a text console | No. Everything is in memory |
| **Installed from the ISO** onto a disk | the same system, booting from that disk (section 4) | Yes |
| **The packages on Ubuntu 24.04** you already have | `omni`, `why`, the model server, the kernel module and BPF objects, on your own machine | Yes |

What none has yet: a desktop, Secure Boot, and an arm64 image for boards. See
[Status](../README.md#status).

## 1. Get the ISO

**Download it** from the release:
[Omnia OS 0.7.1](https://github.com/Sabk0926/Omnia-os/releases/tag/omnia-v0.7.1).
Download both files: the ISO (about 1.1 GB) and its `.sha256` checksum.

```bash
curl -LO https://github.com/Sabk0926/Omnia-os/releases/download/omnia-v0.7.1/omnia-0.7.1-amd64.iso
curl -LO https://github.com/Sabk0926/Omnia-os/releases/download/omnia-v0.7.1/omnia-0.7.1-amd64.iso.sha256
sha256sum -c omnia-0.7.1-amd64.iso.sha256    # prints "omnia-0.7.1-amd64.iso: OK"
```

On Windows, `certutil -hashfile omnia-0.7.1-amd64.iso SHA256` prints the hash to
compare with the one in the `.sha256` file. On macOS, use `shasum -a 256 -c` in place of
`sha256sum -c`.

The released ISO is the image that booted in CI and passed all 80 self-test checks, not a
rebuild of it. Newer releases are listed on the
[releases page](https://github.com/Sabk0926/Omnia-os/releases).

To run something newer than the latest release, get an image another way:

- **Build it yourself** on Ubuntu 24.04, as root. It takes three commands; see
  [images/BUILDING.md](../images/BUILDING.md). It produces
  `images/iso/out/omnia-0.7.1-amd64.iso`.
- **Have GitHub build it.** In the repository, open Actions → Omnia ISO → Run workflow.
  That needs write access to the repository. When the run finishes, download the
  `omnia-iso` artifact from the run's page. You have to be signed in to GitHub to
  download it, it comes as a zip with the ISO inside, and GitHub deletes it after 3
  days.

## 2. Run it in a virtual machine

This is the easiest way to try it. Any x86-64 hypervisor works.

| Setting | Value |
|---|---|
| Guest type | Ubuntu 64-bit, or Linux 64-bit |
| CPUs | 2 or more. The model runs on the CPU, and more cores make it faster |
| Memory | 4 GB, or **8 GB to try the local model**. On a live system the 3.3 GB model file is held in RAM |
| Disk | none needed |
| Firmware | BIOS or UEFI, both work. **Turn Secure Boot off** |
| Network | the default NAT. The image configures any wired interface by DHCP |

**QEMU** on Linux, with KVM:

```bash
qemu-system-x86_64 -enable-kvm -cpu host -smp 4 -m 8G \
    -cdrom omnia-0.7.1-amd64.iso -boot d \
    -nic user,model=virtio-net-pci
```

For UEFI, add the firmware from the `ovmf` package:

```bash
cp /usr/share/OVMF/OVMF_VARS_4M.fd vars.fd
qemu-system-x86_64 -enable-kvm -cpu host -smp 4 -m 8G -machine q35 \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,format=raw,file=vars.fd \
    -cdrom omnia-0.7.1-amd64.iso \
    -nic user,model=virtio-net-pci
```

**Other hypervisors:**

- **virt-manager or GNOME Boxes:** create a VM from the ISO and choose "Ubuntu 24.04"
  as the OS.
- **VirtualBox:** create a VM of type Linux / Ubuntu (64-bit), with no disk, and attach
  the ISO as the optical drive.
- **VMware:** the same as VirtualBox.
- **Hyper-V:** a Generation 2 VM needs Secure Boot turned off in its settings. A
  Generation 1 VM boots through BIOS and doesn't need that.

**Apple Silicon Macs** can only emulate x86-64, for example in UTM. Omnia boots there,
but slowly, and the model is too slow to be useful. An arm64 image isn't built yet.

## 3. Or boot a PC from USB

1. Write the ISO to a USB stick of at least 2 GB. This erases the stick.
   - **Linux:** `sudo dd if=omnia-0.7.1-amd64.iso of=/dev/sdX bs=4M status=progress conv=fsync`.
     Check `/dev/sdX` with `lsblk` first: `dd` overwrites whatever device you name.
   - **Windows:** use Rufus and choose DD image mode when it asks.
   - **macOS, Windows or Linux:** balenaEtcher also works.
2. In the PC's firmware settings, **turn off Secure Boot**. The image's GRUB isn't signed
   yet.
3. Boot from the stick. Most PCs open a boot menu with F12, F11, F8 or Esc.
4. **Get online.** A network cable works at once. For Wi-Fi, `omni wifi` lists the
   networks in range and `sudo omni wifi connect NAME` joins one (it asks for the
   password). The installer offers the same when no cable is connected, and the
   installed system keeps the network.

Nothing is written to the PC's disks unless you choose to install. Remove the stick and
reboot, and the machine is exactly as it was.

## 4. Install it on a disk

To keep Omnia, install it from the ISO onto a disk, in a VM or on a PC. **This erases the
whole disk you choose.** Omnia takes the whole disk; it does not install alongside
Windows or another system.

1. Boot the ISO as above, and pick **Install Omnia OS** from the boot menu. Or, from the
   live session, run `sudo omnia-install`.
2. Choose the disk. The disk you booted from is never offered, and a disk smaller than
   8 GB is refused; 32 GB leaves room for the model.
3. Choose your user name and password. You'll use them to log in and for `sudo`.
   Then say whether to download Omnia's models on the first boot (the default is yes):
   Laya, the decision engine (0.4 GB), and with 8 GB of memory or more Gemma, which writes
   answers and plans (3.3 GB, or 5.2 GB with 16 GB). They download in the background once
   the network is up; `omni start` shows how far it has got.
4. Type the disk's name (for example `sda`) to confirm. Nothing is written before this.
5. When it says it's done, remove the ISO or USB stick and press Enter. The machine
   restarts into the installed system. On a UEFI PC the installer also adds **Omnia OS**
   to the firmware's boot menu (often F12, F11 or Esc): choose it there. It goes last
   in the boot order, so the PC still starts Windows, or whatever it started before, by
   default.

It installs the image exactly as it was built, not anything you changed in the live
session. The disk gets GRUB for both BIOS and UEFI, so it boots either way; Secure Boot
must stay off. In a VM, give the disk at least 20 GB and leave Secure Boot off in the VM's
settings.

After installing, `sudo omni update` keeps both Ubuntu and Omnia up to date, and
everything you do, the model included, stays across reboots.

## 5. First steps

The boot menu has two entries: **Omnia OS (live)** and **run the self-test**. Choose
the first.

The machine boots to Omnia's login screen: its logo, its version, the machine's network
address and where to start. On the live session, log in as **`omnia`**, which has no
password; on an installed system, as the user you created. Both can use `sudo`.

```bash
omni start                            # what Omnia is, what to try, and whether its models are here
omni                                  # the inbox: what happened, what needs you
omni doctor --offline                 # check the machine without the model

cat /etc/hostnmae                     # fails...
why                                   # ...and why explains it, with no model

mkdir -p ~/Pictures && echo hello > ~/Pictures/first.txt
sudo omni ask "back up my photos every night" --planner=stub
                                      # builds, tests and installs a real capability
omni capabilities                     # what the machine has taught itself
```

An installed system downloads its models on the first boot if you said yes to the
installer's question. Otherwise, and on the live session, fetch them yourself. They need
network access to `huggingface.co`, and Gemma needs 8 GB of memory:

```bash
sudo omnia-modeld fetch               # downloads Gemma 4 E2B (3.3 GB) and checks it
omni doctor --benchmark               # how fast the model is on this machine
sudo omnia-modeld fetch decisions     # Laya (0.4 GB): routes what you type, fast
sudo omnia-modeld setup               # or both, sized to this machine, as the first boot does
omni eval router --decider decisions  # how it routes typed lines, against the set
omni decide "the package never arrived" --choose billing,shipping,technical
```

Now ask the machine things, straight at the prompt:

```bash
is my disk full                       # it reads df first, then answers and cites it
what is listening on port 22
how much memory is free
please install htop                   # an action: shows the command, runs on a yes
set the timezone to Berlin
back up my documents every night     # something to build: shows the command, builds on a yes
omni actions                          # every action you can ask for, and what was done
omni chat                             # a conversation, for follow-up questions
```

An action is recorded, and `sudo omni undo <id>` takes it back; the id is printed when
it runs, and `omni actions` lists them.

A line only gets an answer when it reads like a sentence and isn't a command, so `ls`
and typos behave as they always have. Leave out apostrophes at the prompt (`whats`, not
`what's`): an apostrophe opens a quote in the shell. In `omni chat` you can type anything.
Without a model, a question still shows what the machine looked at.

`omni ask` now plans with the model instead of the stub. Ask for the backup again and it
says the machine already has one, rather than building a second.

**Run an agent.** Agents are installed like applications. One ships as an example: with
the model fetched, it asks for a sentence once a minute.

```bash
sudo omni agent install /usr/share/omnia/examples/agents/hello --start
omni agent list                       # version, state, model tokens today
sudo omni agent pause hello           # frozen where it stands; resume thaws it
omni agent logs hello
sudo omni agent remove hello
```

It runs as its own user with no privileges, inside the guard, within the memory, CPU and
model budget its `agent.toml` declares; `omnia-modeld queue` shows its share of the model,
and you are always served before it. Copy the example's directory to write your own
(`man omni`, AGENTS AS APPLICATIONS).

The second boot entry runs the same 79-check self-test that CI runs, and prints
`OMNIA-SELFTEST: RESULT PASS` or the checks that failed. It's a quick way to see whether
Omnia works on a particular PC.

**On the live ISO, nothing is kept.** Everything you do, including the downloaded model, is
gone after a reboot. Install it on a disk (section 4) to keep it.

## 6. Install the packages on an existing Ubuntu 24.04

Omnia's parts are ordinary `.deb` packages. Install them on an Ubuntu 24.04 machine to
keep them, and keep the model, across reboots. This is for amd64: arm64 hasn't been
tried. The ISO build installs these same packages into a fresh Ubuntu 24.04 the same way,
which is the evidence that this works; a long-lived desktop install hasn't been tested
beyond that.

**From Omnia's repository.** Each release publishes its packages as a signed apt
repository. Installing `omnia-archive-keyring` trusts Omnia's key and adds the repository,
and `sudo omni update` then keeps the machine current:

```bash
wget https://github.com/Sabk0926/Omnia-os/releases/latest/download/omnia-archive-keyring_0.7.1_all.deb
sudo apt install ./omnia-archive-keyring_0.7.1_all.deb
sudo apt update
sudo apt install linux-headers-generic omnia
```

The key is `EBB5 47F5 3584 F41C F1AE  8DD9 CAFB A2CF 8BCE B04A`. Then skip to "Turn on the
`why` hook" below.

**Or build them yourself.** You need the build tools listed under "What you need" in
[images/BUILDING.md](../images/BUILDING.md); the ISO tools aren't required. Then:

```bash
git clone https://github.com/Sabk0926/Omnia-os.git && cd Omnia-os
sudo packaging/build-debs.sh          # writes packaging/out/*.deb
```

**Install them:**

```bash
cd packaging/out
sudo apt install ./omnia_*.deb ./omnia-cli_*.deb ./omnia-llama_*.deb \
    ./omnia-modeld_*.deb ./omnia-daemon_*.deb ./omnia-kmod-dkms_*.deb ./omnia-bpf_*.deb
```

`omnia-kmod-dkms` builds the kernel module for your running kernel, so that kernel's
headers must be installed. `linux-headers-generic` covers Ubuntu's stock kernel. Leave out
`omnia-selftest`: it only does anything when booted with `omnia.selftest`.

**Turn on the `why` hook.** Login shells get it automatically from `/etc/profile.d`.
Terminal windows start non-login shells, so add the matching line to your shell's
startup file:

```bash
echo '. /usr/share/omnia/shell/omnia.bash' >> ~/.bashrc   # bash
echo '. /usr/share/omnia/shell/omnia.zsh'  >> ~/.zshrc    # zsh
```

**Turn on the guard (optional).** `omniad` acts on its own only while the BPF-LSM guard
is enforcing, and Ubuntu's kernel has the guard's hooks compiled in but switched off.
Without them the daemon watches and records, and says why in `omniad status`. To switch
them on, add `bpf` to the kernel's LSM list. `lsm=` replaces the whole list, so repeat
the one your kernel already uses:

```bash
cat /sys/kernel/security/lsm     # e.g. lockdown,capability,landlock,yama,apparmor
sudoedit /etc/default/grub       # add lsm=<that list>,bpf to GRUB_CMDLINE_LINUX_DEFAULT
sudo update-grub && sudo reboot
```

After the reboot, `omniad status` shows the guard `active` and the mode `autonomous`, and
`/usr/lib/omnia/omnia-guard-populate --plan` lists what it protects on this machine:
the boot disk, sudoers, sshd, PAM, `authorized_keys`, the change ledger and its own pins.
Only `omniad` and what it starts are held to it; you and your own `sudo` are not.

Then continue with [First steps](#5-first-steps). On an installed system, the model and
everything `omni ask` builds stay where they are after a reboot.

**Keep it up to date:**

```bash
omni update --check      # what would change
sudo omni update         # Ubuntu's updates and Omnia's own, then a health check
```

Omnia's packages come from its newest GitHub release, signed with a key the
`omnia-archive-keyring` package pins; apt refuses anything else. After installing,
`omni update` checks that Omnia's services, the guard and the daemon are as healthy as
before, and puts Omnia's packages back as they were if not. `sudo omni undo <id>` takes
an update's Omnia part back later. Ubuntu's part stays either way. Packages you built
yourself rather than took from a release have no `omnia-archive-keyring` until the
repository has a signing key, so on those machines only Ubuntu's updates apply.

**Remove it:**

```bash
sudo apt remove omnia omnia-cli omnia-llama omnia-modeld omnia-daemon omnia-kmod-dkms omnia-bpf
```

`remove` keeps the downloaded model in `/var/lib/omnia/models`, so reinstalling doesn't
download it again. `apt purge omnia-modeld` deletes it. Capabilities that `omni ask`
installed are separate packages, named `omnia-cap-*`. They stay installed until you
remove them.

## When something goes wrong

| Symptom | Cause |
|---|---|
| The firmware refuses to boot the stick, or reports a security violation | Secure Boot is on. Turn it off |
| The screen freezes or goes black while booting | Choose the boot menu's "safe graphics" entry. It boots with `nomodeset`, a basic display, which is all a text console needs |
| No network | `omni wifi` says what the machine has and what is in range. A Wi-Fi chip that does not show up has no driver in this kernel; `omni devices` lists it |
| `omnia-modeld fetch` says there isn't enough memory | The model needs 3.3 GB plus headroom. On a live system the file is in RAM too, so give a VM 8 GB |
| A sentence at the prompt just says "command not found" | It starts with a command's name, or isn't two or more words. Start it with a word like "is", "what", "how" or "show", or use `omni chat` |
| The prompt shows `>` after a question | An apostrophe opened a quote. Press Ctrl-C and type it without the apostrophe, or use `omni chat` |
| `omni ask` or `why` says omnia-modeld is not answering | No model has been fetched yet. Run `sudo omnia-modeld fetch`, or use `--planner=stub` and `why --no-model` |
| `omniad status` says the guard is not loaded | The kernel has no `bpf` in its LSM list. See "Turn on the guard" under [section 6](#6-install-the-packages-on-an-existing-ubuntu-2404) |
| `omniad status` says the guard is degraded | `journalctl -b -u omnia-guard` says what failed. It loads once per boot, so fix it and reboot |
| Deleting `/var/lib/omnia/changes.jsonl` says "Operation not permitted", even as root | The ledger is append-only (`chattr +a`), so the history can grow and not be erased. `sudo chattr -a` it first if you really mean to |
| An agent's requests get HTTP 429 | It has used its model tokens for the day; they start again at 00:00 UTC. `omni agent budget <name>` shows them, and `sudo omni agent budget <name> <tokens a day>` raises them |
| `omni agent install` says the version is already installed | Raise `version` in its `agent.toml`: a new version is an upgrade, the same one is left alone |
| `omni doctor --benchmark` says the context is too small | Raise `context` under `[modeld]` in `/etc/omnia/config.toml` to 2048 or more, then `sudo systemctl restart omnia-modeld` |
