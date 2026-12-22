#!/usr/bin/env bash
# Fetches the pinned Blood UI packages into blood/pkg, which git ignores.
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

# A changed renderer patch also invalidates the cached toolkit.
patch_file="$here/linux-ui.patch"
revision="$commit:$(git hash-object "$patch_file")"
installed=$(cat "$here/pkg/.commit" 2>/dev/null || true)
if [[ "$installed" == "$revision" ]]; then
    echo "blood/pkg is already at $tag"
    exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if [[ "$installed" == "$commit" ]]; then
    # Upgrade an unmodified v0.0.19 cache without another download.
    cp -r "$here/pkg" "$tmp/pkg"
else
    git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$tag" --filter=blob:none --sparse https://github.com/anomalyco/blood "$tmp/blood"
    got=$(git -C "$tmp/blood" rev-parse HEAD)
    if [[ "$got" != "$commit" ]]; then
        echo "setup.sh: $tag is now $got, not the reviewed $commit; not using it" >&2
        exit 1
    fi
    git -C "$tmp/blood" sparse-checkout set pkg/abi pkg/verify pkg/ui
    mkdir "$tmp/pkg"
    cp -r "$tmp/blood/pkg/abi" "$tmp/blood/pkg/verify" "$tmp/blood/pkg/ui" "$tmp/blood/LICENSE" "$tmp/pkg/"
fi
patch --batch --forward --fuzz=0 -p1 -d "$tmp/pkg" < "$patch_file"
echo "$revision" > "$tmp/pkg/.commit"
rm -rf "$here/pkg"
mv "$tmp/pkg" "$here/pkg"
echo "blood/pkg is now at $tag"
