#!/usr/bin/env bash
# Prepares the pinned Blood UI and its Linux renderer in the ignored blood/pkg.
# Blood 0.0.19 has no package registry, so UI code can only be used as workspace members.
set -euo pipefail

tag=v0.0.19
commit=2d107f137191b2c89b36998034017627a48fbf34
here=$(cd "$(dirname "$0")" && pwd)

# The update checker compares against this version. release-please changes only the Rust one.
rust=$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -1)
blood=$(sed -n 's/^pub const VERSION: str = "\(.*\)"/\1/p' "$here/core/src/updates.blood")
if [[ "$rust" != "$blood" ]]; then
    echo "setup.sh: warning: Cargo.toml is $rust but core/src/updates.blood says $blood; make them match" >&2
fi

# Linux also caches a host-specific static library alongside the toolkit.
revision="$commit"
installed=$(cat "$here/pkg/.commit" 2>/dev/null || true)
platform=$(uname -s)
if [[ "$platform" == Linux ]]; then
    patch_file="$here/linux-ui.patch"
    revision+=":$(git hash-object "$patch_file")"
    wgpu_tag=v29.0.1.1
    wgpu_commit=6aed50955d934ac36049ba8d002034841633ae02
    # The UI requests a Vulkan adapter and supplies only WGSL shaders.
    wgpu_features=vulkan,wgsl
    wgpu_patch="$here/linux-wgpu.patch"
    revision+=":linux:$(uname -m):$wgpu_commit:$wgpu_features:$(git hash-object "$wgpu_patch")"
    renderer="$here/pkg/ui/linux/wgpu"
    if [[ "$installed" == "$revision" ]]; then
        for file in libnightcap_wgpu.a webgpu/wgpu.h webgpu/webgpu.h LICENSE.MIT LICENSE.APACHE webgpu/LICENSE; do
            if [[ ! -s "$renderer/$file" ]]; then
                installed=""
                break
            fi
        done
    fi
fi
if [[ "$installed" == "$revision" ]]; then
    echo "blood/pkg is already at $tag"
    exit 0
fi

if [[ "$platform" == Linux ]]; then
    # Force a native build even when Cargo has a different default target.
    if ! host=$(cargo -Vv | sed -n 's/^host: //p') || [[ -z "$host" ]]; then
        echo "setup.sh: activate Rust 1.87 or newer with Cargo on PATH to build the Linux renderer" >&2
        exit 1
    fi
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if [[ "$installed" == "$commit" ]]; then
    # Upgrade an unmodified v0.0.19 cache without another download.
    cp -R "$here/pkg" "$tmp/pkg"
else
    git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$tag" --filter=blob:none --sparse https://github.com/anomalyco/blood "$tmp/blood"
    got=$(git -C "$tmp/blood" rev-parse HEAD)
    if [[ "$got" != "$commit" ]]; then
        echo "setup.sh: $tag is now $got, not the reviewed $commit; not using it" >&2
        exit 1
    fi
    git -C "$tmp/blood" sparse-checkout set pkg/abi pkg/verify pkg/ui
    mkdir "$tmp/pkg"
    cp -R "$tmp/blood/pkg/abi" "$tmp/blood/pkg/verify" "$tmp/blood/pkg/ui" "$tmp/blood/LICENSE" "$tmp/pkg/"
fi
if [[ "$platform" == Linux ]]; then
    # The two-window wait extends the toolkit's ABI only on the Linux host.
    patch --batch --forward --fuzz=0 -p1 -d "$tmp/pkg" < "$patch_file"
    # Verify the parent commit before fetching its pinned WebGPU headers.
    native="$tmp/wgpu-native"
    git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$wgpu_tag" https://github.com/gfx-rs/wgpu-native "$native"
    got=$(git -C "$native" rev-parse HEAD)
    if [[ "$got" != "$wgpu_commit" ]]; then
        echo "setup.sh: wgpu-native $wgpu_tag is now $got, expected $wgpu_commit" >&2
        exit 1
    fi
    git -C "$native" submodule update --init --depth 1 ffi/webgpu-headers
    patch --batch --forward --fuzz=0 -p1 -d "$tmp" < "$wgpu_patch"
    cargo build --release --locked --target "$host" --no-default-features --features "$wgpu_features" \
        --manifest-path "$native/Cargo.toml" --target-dir "$tmp/target"

    # The private link name prevents a system libwgpu_native.so from winning.
    renderer="$tmp/pkg/ui/linux/wgpu"
    mkdir -p "$renderer/webgpu"
    cp "$native/LICENSE.MIT" "$native/LICENSE.APACHE" "$renderer/"
    cp "$native/ffi/webgpu-headers/LICENSE" "$renderer/webgpu/"
    cp "$native/ffi/wgpu.h" "$native/ffi/webgpu-headers/webgpu.h" "$renderer/webgpu/"
    cp "$tmp/target/$host/release/libwgpu_native.a" "$renderer/libnightcap_wgpu.a"
fi
echo "$revision" > "$tmp/pkg/.commit"
rm -rf "$here/pkg"
mv "$tmp/pkg" "$here/pkg"
echo "blood/pkg is now at $tag"
