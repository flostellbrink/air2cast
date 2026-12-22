#!/bin/bash
# usage: build-all.sh
# Builds static release binaries for each target into target/dist. Runs on a
# Mac. Needs the Rust targets below (rustup target add ...). Downloads a
# pinned Zig into target/tools on first use; Zig compiles the C code of ring
# for Linux. Linux binaries link with rust-lld against the musl that Rust
# ships, so they are fully static.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
zig_version=0.14.1
case "$(uname -m)" in
  arm64) zig_arch=aarch64; zig_sha=39f3dc5e79c22088ce878edc821dedb4ca5a1cd9f5ef915e9b3cc3053e8faefa ;;
  x86_64) zig_arch=x86_64; zig_sha=b0f8bdfb9035783db58dd6c19d7dea89892acc3814421853e5752fe4573e5f43 ;;
esac
tools="$root/target/tools"
zig_dir="$tools/zig-$zig_arch-macos-$zig_version"
if [ ! -x "$zig_dir/zig" ]; then
  mkdir -p "$tools"
  archive="$tools/zig.tar.xz"
  curl -sSfL -o "$archive" \
    "https://ziglang.org/download/$zig_version/zig-$zig_arch-macos-$zig_version.tar.xz"
  echo "$zig_sha  $archive" | shasum -a 256 -c - > /dev/null
  tar -xJf "$archive" -C "$tools"
  rm "$archive"
fi

# Rust target, Zig target and CPU for each Linux build. The ARMv6 build runs
# on every Raspberry Pi, the ARMv7 and AArch64 builds on newer ones.
linux_targets=(
  "aarch64-unknown-linux-musl aarch64-linux-musl generic"
  "armv7-unknown-linux-musleabihf arm-linux-musleabihf generic+v7a"
  "arm-unknown-linux-musleabihf arm-linux-musleabihf arm1176jzf_s"
  "x86_64-unknown-linux-musl x86_64-linux-musl x86_64"
)
mac_targets=(aarch64-apple-darwin x86_64-apple-darwin)

dist="$root/target/dist"
mkdir -p "$dist" "$tools/cc"
ar="$tools/cc/ar"
printf '#!/bin/sh\nexec "%s" ar "$@"\n' "$zig_dir/zig" > "$ar"
chmod +x "$ar"
for entry in "${linux_targets[@]}"; do
  read -r target zig_target cpu <<< "$entry"
  cc="$tools/cc/$target-cc"
  # cc-rs adds --target with the Rust triple, which Zig does not accept.
  cat > "$cc" <<EOF
#!/bin/sh
for arg; do
  shift
  case "\$arg" in --target=*) ;; *) set -- "\$@" "\$arg" ;; esac
done
exec "$zig_dir/zig" cc -target $zig_target -mcpu=$cpu "\$@"
EOF
  chmod +x "$cc"
  var=$(echo "$target" | tr 'a-z-' 'A-Z_')
  env "CC_${target//-/_}=$cc" "AR_${target//-/_}=$ar" \
    "CARGO_TARGET_${var}_LINKER=rust-lld" \
    cargo build --manifest-path "$root/Cargo.toml" -q --release --bin air2cast --target "$target"
  cp "$root/target/$target/release/air2cast" "$dist/air2cast-$target"
done
for target in "${mac_targets[@]}"; do
  cargo build --manifest-path "$root/Cargo.toml" -q --release --bin air2cast --target "$target"
  cp "$root/target/$target/release/air2cast" "$dist/air2cast-$target"
done
ls -l "$dist"
