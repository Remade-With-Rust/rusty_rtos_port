"""Instructions in each `row_*` function plus, once per call site, the port
functions it calls: so a row reads the same whether the port's body was inlined
or not. A function outside the port (`memset`) counts its call only."""
import re, sys
own, calls, fn, lit = {}, {}, None, None
for l in open(sys.argv[1], encoding="utf-8", errors="replace"):
    if m := re.match(r"^[0-9a-f]+ <(\S+)>:$", l):
        fn, lit = m[1], None
        if fn.startswith(".literal."): lit, fn = fn[9:], None
        else: own.setdefault(fn, 0)
    elif lit and (m := re.search(r"R_XTENSA_32\s+(\S+)", l)): calls.setdefault(lit, []).append(m[1])
    elif fn and re.match(r"^ +[0-9a-f]+:\t(?!ill|nop)[a-z]", l): own[fn] += 1
def total(f): return own.get(f, 0) + sum(total(c) for c in calls.get(f, []) if c in own and c != f)
for f in sorted(own):
    if f.startswith("row_"): print(f"ROW {f[4:]} static={total(f)}")
