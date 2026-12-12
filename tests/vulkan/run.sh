#!/bin/sh
# Prove the packaged Vulkan backend works, without a GPU.
#
#   tests/vulkan/run.sh [debs-dir]     default: packaging/out
#
# Mesa's lavapipe is a Vulkan driver that runs on the CPU, so a machine with
# no GPU (a CI runner) still has a Vulkan device. The backend ignores CPU
# devices unless told otherwise, which is right for a real machine and why
# GGML_VK_VISIBLE_DEVICES names lavapipe here. This proves the package: the
# backend loads beside llama-server, finds a device, and computes a completion
# on it. How fast a real GPU is, is measured on one.
#
# Needs mesa-vulkan-drivers (lavapipe) and curl. Unpacks the packages into a
# scratch directory; installs nothing.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
DISTRO=$(cd "$HERE/../.." && pwd)
VERSION=$(cat "$DISTRO/VERSION")
DEBS=${1:-$DISTRO/packaging/out}
PORT=${PORT:-47931}

log() { echo "vulkan: $*" >&2; }
die() { log "$*"; exit 1; }

for p in omnia-llama omnia-llama-vulkan omnia-selftest; do
	ls "$DEBS/${p}_${VERSION}_"*.deb >/dev/null 2>&1 || die "no $p $VERSION package in $DEBS"
done
ls /usr/lib/x86_64-linux-gnu/libvulkan_lvp.so >/dev/null 2>&1 ||
	die "no lavapipe: apt install mesa-vulkan-drivers"

work=$(mktemp -d)
server=
trap '[ -n "$server" ] && kill "$server" 2>/dev/null; rm -rf "$work"' EXIT
for p in omnia-llama omnia-llama-vulkan omnia-selftest; do
	dpkg-deb -x "$DEBS/${p}_${VERSION}_"*.deb "$work"
done
bin=$work/usr/lib/omnia/llama/llama-server
model=$work/usr/lib/omnia/selftest/stories260K.gguf

# Only lavapipe, whatever else the machine has.
lavapipe=$(vulkaninfo --summary 2>/dev/null | awk '/^GPU[0-9]+:/ {gpu=$1} /deviceName/ && /llvmpipe/ {sub(":", "", gpu); sub("GPU", "", gpu); print gpu; exit}')
[ -n "$lavapipe" ] || die "vulkaninfo does not list lavapipe (llvmpipe)"
export GGML_VK_VISIBLE_DEVICES=$lavapipe

devices=$("$bin" --list-devices 2>&1) || { printf '%s\n' "$devices"; die "llama-server --list-devices failed"; }
printf '%s\n' "$devices" | grep -q 'Vulkan0' || { printf '%s\n' "$devices"; die "the Vulkan backend did not load or found no device"; }
log "devices: $(printf '%s\n' "$devices" | grep Vulkan0 | sed 's/^ *//')"

"$bin" --model "$model" --host 127.0.0.1 --port "$PORT" --ctx-size 512 \
	--n-gpu-layers all --device Vulkan0 --no-webui --verbose > "$work/server.log" 2>&1 &
server=$!
for _ in $(seq 60); do
	curl -sf "http://127.0.0.1:$PORT/health" >/dev/null 2>&1 && break
	kill -0 "$server" 2>/dev/null || { tail -20 "$work/server.log"; die "llama-server exited"; }
	sleep 1
done
# "offloaded 6/6 layers to GPU": every layer, not some.
offloaded=$(sed -n 's/.*offloaded \([0-9]*\/[0-9]*\) layers to GPU.*/\1/p' "$work/server.log" | head -1)
[ -n "$offloaded" ] && [ "${offloaded%/*}" = "${offloaded#*/}" ] ||
	{ grep -i 'load_tensors' "$work/server.log" | tail -20; die "not every layer went to the Vulkan device: ${offloaded:-none}"; }
answer=$(curl -sf "http://127.0.0.1:$PORT/completion" \
	-d '{"prompt": "Once upon a time", "n_predict": 16, "temperature": 0}') ||
	{ tail -20 "$work/server.log"; die "the completion failed"; }
printf '%s' "$answer" | grep -q '"content"' || die "no completion: $answer"
log "offloaded $offloaded layers to Vulkan0"
log "completion on Vulkan: $(printf '%s' "$answer" | sed -n 's/.*"content":"\([^"]*\)".*/\1/p' | head -c 80)"
log "PASS"
