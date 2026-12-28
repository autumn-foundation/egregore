#!/usr/bin/env python3
"""NON-PRODUCTION. POST-HOC (not registered, not in the verdict): tier 2 from what the new store
holds (function sources and `use` lines of the file) in place of the whole file text, and the
bytes of caller source that one answer must read. usage: as order.py"""
import importlib.util, json, pathlib, re, sys
spec = importlib.util.spec_from_file_location("order", pathlib.Path(__file__).parent / "order.py")
o = importlib.util.module_from_spec(spec); spec.loader.exec_module(o)
USE = re.compile(rb"^\s*(?:pub(?:\([^)]*\))?\s+)?use\s[^;]*;", re.M)
base = pathlib.Path(sys.argv[1]).parent
real_load = o.load
def load(name, root, base):
    syms, judged, true, rate, seen, text = real_load(name, root, base)
    spans = {}
    for s in syms.values(): spans.setdefault(s["repo_relative_path"], []).append((s["span"]["start_byte"], s["span"]["end_byte"]))
    sizes = {k: s["span"]["end_byte"] - s["span"]["start_byte"] for k, s in syms.items()}
    most = max((sum(sizes.get(o.short(a), 0) for a, _ in json.loads(l)["rows"]) for l in open(base / f"{name}.rows")), default=0)
    print(name, "widest answer reads", round(most / 1e6, 2), "MB of caller source", file=sys.stderr)
    kept = {}
    def store_text(p):
        # blank what the store does not hold, so that byte offsets stay
        if p not in kept:
            b = text(p); keep = bytearray(b" " * len(b))
            for s, e in spans.get(p, []) + [m.span() for m in USE.finditer(b)]: keep[s:e] = b[s:e]
            kept[p] = bytes(keep)
        return kept[p]
    return syms, judged, true, rate, seen, store_text
o.load = load
o.main()
