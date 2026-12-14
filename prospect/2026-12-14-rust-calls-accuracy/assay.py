#!/usr/bin/env python3
"""NON-PRODUCTION Prospect apparatus: compare Egregore Rust CALLS edges to a rust-analyzer SCIP oracle.

usage: assay.py <repo_root> <graph.jsonl> <index.scip> <out.json>
See PREREG.md for the definitions this implements. Never merges.
"""
import json, re, sys, collections

FN_KINDS = {"function", "method", "test"}  # a #[test] fn is a function (run-1 apparatus fix, see REPORT)

# ---- minimal protobuf wire decoder (SCIP) ----
def varint(b, i):
    r = s = 0
    while True:
        x = b[i]; i += 1
        r |= (x & 0x7F) << s; s += 7
        if not x & 0x80:
            return r, i

def fields(b):
    i, n = 0, len(b)
    while i < n:
        key, i = varint(b, i)
        f, wt = key >> 3, key & 7
        if wt == 0:
            v, i = varint(b, i)
        elif wt == 2:
            ln, i = varint(b, i); v = b[i:i + ln]; i += ln
        elif wt == 1:
            v = b[i:i + 8]; i += 8
        elif wt == 5:
            v = b[i:i + 4]; i += 4
        else:
            raise ValueError(wt)
        yield f, wt, v

def packed(v):
    out, i = [], 0
    while i < len(v):
        x, i = varint(v, i)
        out.append(x if x < 2**31 else x - 2**32)
    return out

def load_scip(path):
    docs = []
    for f, _, v in fields(open(path, "rb").read()):
        if f != 2:
            continue
        d = {"path": None, "occ": [], "enc": 0}
        for g, wt, w in fields(v):
            if g == 1: d["path"] = w.decode()
            elif g == 6: d["enc"] = w
            elif g == 2:
                o = {"range": [], "symbol": "", "roles": 0}
                for h, wt2, x in fields(w):
                    if h == 1: o["range"] = packed(x) if wt2 == 2 else o["range"] + [x]
                    elif h == 2: o["symbol"] = x.decode()
                    elif h == 3: o["roles"] = x
                d["occ"].append(o)
        docs.append(d)
    return docs

def main():
    root, graph, scip, out = sys.argv[1:5]
    recs = [json.loads(l) for l in open(graph)]
    nodes = {r["id"]: r for r in recs if r["record_type"] == "node"}
    syms = [r for r in nodes.values() if r.get("kind") == "Symbol" and r.get("symbol_kind") in FN_KINDS and r.get("span")]
    by_file = collections.defaultdict(list)
    for s in syms:
        by_file[s["repo_relative_path"]].append(s)

    def innermost(path, byte):
        best = None
        for s in by_file.get(path, ()):
            sp = s["span"]
            if sp["start_byte"] <= byte < sp["end_byte"]:
                if best is None or sp["end_byte"] - sp["start_byte"] < best["span"]["end_byte"] - best["span"]["start_byte"]:
                    best = s
        return best["id"] if best else None

    src_cache, line_cache = {}, {}
    def src(path):
        if path not in src_cache:
            try:
                src_cache[path] = open(f"{root}/{path}", "rb").read()
            except OSError:
                src_cache[path] = None
            b = src_cache[path] or b""
            starts = [0] + [m.end() for m in re.finditer(rb"\n", b)]
            line_cache[path] = starts
        return src_cache[path]

    def to_byte(path, line, ch, enc):
        b = src(path)
        starts = line_cache[path]
        if b is None or line >= len(starts):
            return None
        ls = starts[line]
        if enc in (0, 1):  # unspecified / UTF8 code units
            return ls + ch
        le = starts[line + 1] if line + 1 < len(starts) else len(b)
        text = b[ls:le].decode("utf-8", "replace")
        if enc == 2:  # UTF16
            units = 0; idx = 0
            while idx < len(text) and units < ch:
                units += 2 if ord(text[idx]) > 0xFFFF else 1; idx += 1
            return ls + len(text[:idx].encode())
        return ls + len(text[:ch].encode())  # UTF32

    docs = load_scip(scip)
    defs = {}
    for d in docs:
        for o in d["occ"]:
            if o["roles"] & 1 and not o["symbol"].startswith("local "):
                r = o["range"]
                defs.setdefault(o["symbol"], (d["path"], to_byte(d["path"], r[0], r[1], d["enc"])))

    oracle, fail_caller, fail_callee, calls_seen = set(), 0, 0, 0
    fail_callee_examples = collections.Counter()
    for d in docs:
        b = src(d["path"])
        if b is None:
            continue
        for o in d["occ"]:
            if o["roles"] & 1 or o["symbol"] not in defs:
                continue
            r = o["range"]
            end_line, end_ch = (r[0], r[2]) if len(r) == 3 else (r[2], r[3])
            sb, eb = to_byte(d["path"], r[0], r[1], d["enc"]), to_byte(d["path"], end_line, end_ch, d["enc"])
            if sb is None or eb is None:
                continue
            tail = b[eb:eb + 64].lstrip()
            if not (tail.startswith(b"(") or tail.startswith(b"::<")):
                continue
            calls_seen += 1
            caller = innermost(d["path"], sb)
            dp, db = defs[o["symbol"]]
            callee = innermost(dp, db) if db is not None else None
            if caller is None:
                fail_caller += 1; continue
            if callee is None:
                fail_callee += 1
                fail_callee_examples[o["symbol"].split(" ")[-1][-60:]] += 1
                continue
            oracle.add((caller, callee))

    eg_res, eg_all, eg_by_res = set(), set(), collections.defaultdict(set)
    res_nonfn = 0
    for r in recs:
        if r.get("label") != "CALLS":
            continue
        s, t = nodes.get(r["source"]), nodes.get(r["target"])
        if not s or not t or s.get("kind") != "Symbol" or t.get("kind") != "Symbol":
            continue
        e = (r["source"], r["target"])
        eg_all.add(e)
        res = r.get("resolution", "absent")
        eg_by_res[res].add(e)
        if res == "resolved":
            eg_res.add(e)
            if t.get("symbol_kind") not in FN_KINDS:
                res_nonfn += 1

    # control: textual name match ("grep resolver")
    simple = collections.defaultdict(set)
    for s in syms:
        simple[re.split(r"::|\.", s["name"])[-1]].add(s["id"])
    control = set()
    tok = re.compile(rb"\b([A-Za-z_][A-Za-z0-9_]*)\s*(?:\(|::<)")
    for path, ss in by_file.items():
        b = src(path)
        if b is None:
            continue
        for m in tok.finditer(b):
            name = m.group(1).decode()
            if name not in simple or b[max(0, m.start() - 3):m.start()] == b"fn ":
                continue
            caller = innermost(path, m.start())
            if caller:
                for c in simple[name]:
                    control.add((caller, c))

    def pr(e):
        tp = len(e & oracle)
        return {"edges": len(e), "tp": tp, "precision": tp / len(e) if e else None, "recall": tp / len(oracle) if oracle else None}

    mapped_total = calls_seen
    result = {
        "oracle_call_occurrences": calls_seen,
        "oracle_edges": len(oracle),
        "mapping_fail_caller": fail_caller,
        "mapping_fail_callee": fail_callee,
        "mapping_fail_rate": (fail_caller + fail_callee) / mapped_total if mapped_total else None,
        "top_unmapped_callees": fail_callee_examples.most_common(8),
        "egregore_resolved": pr(eg_res),
        "egregore_resolved_target_not_fn": res_nonfn,
        "egregore_all_symbol_calls": pr(eg_all),
        "egregore_by_resolution": {k: pr(v) for k, v in sorted(eg_by_res.items())},
        "control_name_match": pr(control),
        "fn_symbols": len(syms),
    }
    json.dump(result, open(out, "w"), indent=1, sort_keys=True)
    print(json.dumps(result, indent=1, sort_keys=True))

if __name__ == "__main__":
    main()

