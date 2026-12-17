#!/bin/sh
# Every `unsafe` block or fn in src/ must be preceded (within 3 lines of the end of the
# comment) by a `// SAFETY:` comment.
set -eu
fail=0
for f in src/*.rs; do
    awk -v f="$f" '
        /SAFETY:/ { last = NR; insafe = 1; next }
        insafe && /^[ ]*\/\// { last = NR; next }
        { insafe = 0 }
        /unsafe[ ]*(\{|fn|extern)/ && $0 !~ /^[ ]*\/\// {
            n++
            if (NR - last > 3) { printf "%s:%d: unsafe without SAFETY comment\n", f, NR; bad = 1 }
        }
        END { exit bad }' "$f" || fail=1
done
echo "unsafe sites: $(grep -En 'unsafe[ ]*(\{|fn|extern)' src/*.rs | grep -vc '^\S*:[0-9]*:\s*//')"
exit $fail
