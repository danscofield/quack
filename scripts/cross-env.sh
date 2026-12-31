# Source this file to cross-compile the kernel ELF on a host without an
# aarch64-linux-musl C toolchain (for example macOS), using `zig` as the C/C++ compiler:
#
#     . scripts/cross-env.sh && cargo xtask build --config xtask/smoke/quack.toml
#
# It writes compiler wrappers and a C++ runtime archive into target/cross and exports:
# - CC/CXX/AR/RANLIB for aarch64-unknown-linux-musl (BoringSSL is built with CMake through them),
# - BINDGEN_EXTRA_CLANG_ARGS so bindgen finds the musl headers,
# - QUACK_TARGET_LIB_DIRS, where `cargo xtask build` finds `libstdc++.a` (zig's libc++
#   and libc++abi merged under that name, since BoringSSL links `-lstdc++`).
# Hosts with a native aarch64-linux-musl toolchain do not need this.

_quack_root=$(cd "$(dirname "${BASH_SOURCE[0]:-${(%):-%x}}")/.." && pwd)
_quack_dir="$_quack_root/target/cross"
mkdir -p "$_quack_dir/lib"

if ! command -v zig >/dev/null 2>&1; then
    echo "cross-env: zig not found on PATH" >&2
    return 1 2>/dev/null || exit 1
fi

# zig wants its own target syntax; drop the clang-style `--target`/`-target` that cc-rs and
# CMake pass, and select aarch64-linux-musl. Older CMake on macOS also adds `-arch`,
# `-isysroot`, and `-mmacosx-version-min`, which zig rejects for a Linux target.
for _tool in cc c++; do
    cat >"$_quack_dir/zig-$_tool" <<EOF
#!/bin/sh
skip=0
for a in "\$@"; do
    shift
    if [ \$skip = 1 ]; then skip=0; continue; fi
    case "\$a" in
        --target=*|-target=*) ;;
        -target|--target|-arch|-isysroot) skip=1 ;;
        -mmacosx-version-min=*) ;;
        *) set -- "\$@" "\$a" ;;
    esac
done
exec zig $_tool -target aarch64-linux-musl "\$@"
EOF
    chmod +x "$_quack_dir/zig-$_tool"
done
# CMake picks `<ar>`'s sibling `*-ranlib`; without it, it falls back to the host ranlib,
# which on macOS empties ELF archives.
for _tool in ar ranlib; do
    printf '#!/bin/sh\nexec zig %s "$@"\n' "$_tool" >"$_quack_dir/zig-$_tool"
    chmod +x "$_quack_dir/zig-$_tool"
done

if [ ! -f "$_quack_dir/lib/libstdc++.a" ]; then
    # Building a static C++ program makes zig compile libc++ and libc++abi for the target.
    _probe="$_quack_dir/probe"
    printf '#include <optional>\n#include <variant>\nint main(){std::optional<int> o; return o.has_value();}\n' >"$_probe.cpp"
    rm -f "$_probe"
    ZIG_VERBOSE_LINK=1 zig c++ -target aarch64-linux-musl -static "$_probe.cpp" -o "$_probe" 2>"$_probe.log" || {
        echo "cross-env: zig c++ failed, see $_probe.log" >&2
        return 1 2>/dev/null || exit 1
    }
    _cxx=$(tr ' ' '\n' <"$_probe.log" | grep '/libc++\.a$' | head -n1)
    _cxxabi=$(tr ' ' '\n' <"$_probe.log" | grep '/libc++abi\.a$' | head -n1)
    if [ -z "$_cxx" ] || [ -z "$_cxxabi" ]; then
        echo "cross-env: could not locate zig's libc++.a/libc++abi.a, see $_probe.log" >&2
        return 1 2>/dev/null || exit 1
    fi
    _ar=$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-ar
    printf 'create %s\naddlib %s\naddlib %s\nsave\nend\n' "$_quack_dir/lib/libstdc++.a" "$_cxx" "$_cxxabi" | "$_ar" -M
fi

_zig_inc="$(zig env | sed -n 's/.*\.lib_dir = "\(.*\)",/\1/p')/libc/include"
export CC_aarch64_unknown_linux_musl="$_quack_dir/zig-cc"
export CXX_aarch64_unknown_linux_musl="$_quack_dir/zig-c++"
export AR_aarch64_unknown_linux_musl="$_quack_dir/zig-ar"
export RANLIB_aarch64_unknown_linux_musl="$_quack_dir/zig-ranlib"
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_musl="-isystem $_zig_inc/aarch64-linux-musl -isystem $_zig_inc/generic-musl -isystem $_zig_inc/any-linux-any"
export QUACK_TARGET_LIB_DIRS="$_quack_dir/lib"
unset _quack_root _quack_dir _tool _probe _cxx _cxxabi _ar _zig_inc
