#!/bin/sh
# Fail if noark and noark-recovery share code (AGENTS.md, "Two packages, no
# shared code"). The reader parses the bucket formats itself, so that a writer
# bug cannot hide itself from it. CI runs this in the lint job; it works from
# any directory in the repository.
set -eu

cd "$(dirname "$0")/.."

# Every dependency of the package on every target, dev and build ones included.
tree_of() {
    cargo tree --locked --package "$1" --edges normal,build,dev --target all \
        --prefix none --format '{p}'
}

# Separate assignments, so that a failing cargo stops the script under set -e
# instead of looking like an empty, harmless tree.
writer_tree=$(tree_of noark)
reader_tree=$(tree_of noark-recovery)

status=0
for root in "noark:$writer_tree" "noark-recovery:$reader_tree"; do
    name=${root%%:*}
    if ! printf '%s\n' "${root#*:}" | grep -q "^$name v"; then
        echo "error: cargo tree did not list $name itself; this check proves nothing" >&2
        status=1
    fi
done
if printf '%s\n' "$writer_tree" | grep -q '^noark-recovery v'; then
    echo "error: noark depends on noark-recovery" >&2
    status=1
fi
if printf '%s\n' "$reader_tree" | grep -q '^noark v'; then
    echo "error: noark-recovery depends on noark" >&2
    status=1
fi

# Nor may either package compile someone else's source files into itself.
if grep -rnE --include='*.rs' --exclude-dir=target \
    '#\[path[[:space:]]*=|(^|[^[:alnum:]_])include![[:space:]]*\(' .; then
    echo "error: #[path] or include! above; each package keeps its own source files" >&2
    status=1
fi

if [ "$status" -eq 0 ]; then
    echo "noark and noark-recovery share no code"
fi
exit "$status"
