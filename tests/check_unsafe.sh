#!/bin/sh
# Rust enforces deny(unsafe_code) outside the reviewed exceptions.
# Check the associated SAFETY comments, including impls and unsafe attributes.
set -eu
find src -name '*.rs' -exec awk '
    FNR == 1 { last = -10; insafe = 0 }
    /SAFETY:/ { last = FNR; insafe = 1; next }
    insafe && /^[[:space:]]*\/\// { last = FNR; next }
    { insafe = 0 }
    /^[[:space:]]*\/\// { next }
    /(^|[^[:alnum:]_])unsafe([^[:alnum:]_]|$)/ {
        n++
        if (FNR - last > 3) {
            printf "%s:%d: unsafe without SAFETY comment\n", FILENAME, FNR
            bad = 1
        }
    }
    END { printf "unsafe sites: %d\n", n; exit bad }
' {} +
