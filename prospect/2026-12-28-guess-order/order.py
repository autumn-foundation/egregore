#!/usr/bin/env python3
"""NON-PRODUCTION Prospect apparatus (PREREG.md). Never merges.

usage: order.py OUT.json NAME=ROOT ...   (reads NAME.sym, NAME.rows, NAME.scip next to OUT.json)
"""
import collections, importlib.util, json, os, pathlib, random, re, sys

HERE = pathlib.Path(__file__).parent
spec = importlib.util.spec_from_file_location("assay_v2", HERE / "assay_v2.py")
v2 = importlib.util.module_from_spec(spec); spec.loader.exec_module(v2)
IDENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
KS = (10, 20, 50, 200)
short = lambda i: i.split(":")[-1][:32]

def split_owner(name):
    """(owner identifier or None, short name): the part before the last top-level `::`."""
    depth, cut = 0, None
    for i, c in enumerate(name):
        if c in "<([": depth += 1
        elif c in ">)]" and name[i - 1] != "-": depth -= 1
        elif c == ":" and depth == 0 and name[i:i + 2] == "::": cut = i
    if cut is None: return None, name
    head, tail = name[:cut], name[cut + 2:]
    while True:
        bare = re.sub(r"<[^<>]*>", "", head)
        if bare == head: break
        head = bare
    head = head.split(" for ")[-1]
    ids = [x for x in IDENT.findall(head) if x not in ("impl", "dyn", "mut", "const")]
    return (ids[-1] if ids else None), tail

def load(name, root, base):
    syms = {}
    for l in open(base / f"{name}.sym"):
        r = json.loads(l); syms[short(r["id"])] = r
    by_file = collections.defaultdict(list)
    for k, s in syms.items(): by_file[s["repo_relative_path"]].append((s["span"]["start_byte"], s["span"]["end_byte"], k))
    src = {}
    def text(p):
        if p not in src:
            try: src[p] = open(f"{root}/{p}", "rb").read()
            except OSError: src[p] = None
        return src[p]
    starts = {}
    def to_byte(p, line, ch, enc):
        b = text(p)
        if p not in starts: starts[p] = [0] + [m.end() for m in re.finditer(rb"\n", b or b"")]
        st = starts[p]
        if b is None or line >= len(st): return None
        if enc in (0, 1): return st[line] + ch
        t = b[st[line]:st[line + 1] if line + 1 < len(st) else len(b)].decode("utf-8", "replace")
        if enc == 2:
            u = i = 0
            while i < len(t) and u < ch: u += 2 if ord(t[i]) > 0xFFFF else 1; i += 1
            return st[line] + len(t[:i].encode())
        return st[line] + len(t[:ch].encode())
    def innermost(p, b):
        hit = [(e - s, k) for s, e, k in by_file.get(p, ()) if s <= b < e]
        return min(hit)[1] if hit else None
    docs = v2.load_scip(base / f"{name}.scip")
    count, at = collections.Counter(), {}
    for d in docs:
        for o in d["occ"]:
            if o["roles"] & 1 and o["symbol"].endswith(")."):
                count[o["symbol"]] += 1
                at[o["symbol"]] = (d["path"], to_byte(d["path"], o["range"][0], o["range"][1], d["enc"]))
    holders = collections.defaultdict(list)
    for s, n in count.items():
        if n == 1 and at[s][1] is not None:
            h = innermost(*at[s])
            if h: holders[h].append(s)
    judged = {h: v[0] for h, v in holders.items() if len(v) == 1}
    back = {v: h for h, v in judged.items()}
    true, seen, ok = collections.defaultdict(set), 0, 0
    for d in docs:
        b = text(d["path"])
        if b is None: continue
        for o in d["occ"]:
            if o["roles"] & 1 or o["symbol"] not in count or o["symbol"].startswith("local "): continue
            r = o["range"]
            el, ec = (r[0], r[2]) if len(r) == 3 else (r[2], r[3])
            sb, eb = to_byte(d["path"], r[0], r[1], d["enc"]), to_byte(d["path"], el, ec, d["enc"])
            if sb is None or eb is None: continue
            tail = b[eb:eb + 64].lstrip()
            if not (tail.startswith(b"(") or tail.startswith(b"::<")): continue
            seen += 1
            c, t = innermost(d["path"], sb), back.get(o["symbol"])
            if c in judged and t: ok += 1; true[t].add(c)
    return syms, judged, true, (ok / seen if seen else 0), seen, text

def recall(order, true, k):
    return len(set(order[:k]) & true) / min(k, len(true))

def assay(name, root, base):
    syms, judged, true, rate, seen, text = load(name, root, base)
    crates = {}
    def crate(p):
        d = os.path.dirname(p)
        if d not in crates:
            x = d
            while x and not os.path.exists(f"{root}/{x}/Cargo.toml"): x = os.path.dirname(x)
            crates[d] = x
        return crates[d]
    file_ids, own_ids = {}, {}
    def words(b): return set(IDENT.findall(b.decode("utf-8", "replace")))
    def in_file(p):
        if p not in file_ids: file_ids[p] = words(text(p))
        return file_ids[p]
    def in_own(k):
        if k not in own_ids:
            s = syms[k]; own_ids[k] = words(text(s["repo_relative_path"])[s["span"]["start_byte"]:s["span"]["end_byte"]])
        return own_ids[k]
    out, lens, funnel, foreign = [], [], collections.Counter(), 0
    for l in open(base / f"{name}.rows"):
        r = json.loads(l)
        assert r["ok"] and r["total"] == len(r["rows"]), r["target"]
        t = short(r["target"])
        rows = [(short(a), c) for a, c in r["rows"]]
        if rows: funnel["with_guesses"] += 1; lens.append(len(rows))
        if len(rows) <= 20: continue
        funnel["over_20"] += 1
        if t not in judged: continue
        funnel["judged"] += 1
        T = true.get(t, set()) & {a for a, _ in rows}
        if not T: funnel["no_true_caller"] += 1; continue
        O, sname = split_owner(syms[t]["name"])
        tp = syms[t]["repo_relative_path"]
        tiers = []
        for a, _ in rows:
            s = syms.get(a)
            if s is None: tiers.append((False,) * 4); foreign += 1; continue  # caller that is a File or no function
            p = s["repo_relative_path"]
            tiers.append((O in in_own(a) if O else False, p == tp, O in in_file(p) if O else False, crate(p) == crate(tp)))
        inc = [a for a, _ in rows]
        by = lambda key: [inc[i] for i in sorted(range(len(inc)), key=lambda i: (key(tiers[i]), i))]
        orders = {"incumbent": inc,
                  "challenger": by(lambda x: x.index(True) if True in x else 4)}
        for i, n in enumerate(("own_text", "same_file", "file_text", "same_crate")): orders["only_" + n] = by(lambda x, i=i: not x[i])
        n = len(rows)
        out.append({"t": t, "name": syms[t]["name"], "cluster": sname, "owner": O, "rows": n, "true": len(T),
                    "choices": len({c for _, c in rows}),
                    "top_decided_by_path": rows[0][1] == rows[20][1],
                    "R": {o: {k: recall(v, T, k) for k in KS} for o, v in orders.items()},
                    "chance": {k: (len(T) * min(k, n) / n) / min(k, len(T)) for k in KS}})
    lens.sort()
    return {"judged_rate": rate, "oracle_calls": seen, "targets": out, "funnel": dict(funnel), "rows_not_function": foreign,
            "list_len": {"median": lens[len(lens) // 2], "p90": lens[int(len(lens) * .9)], "max": lens[-1]} if lens else {}}

def mean(x): x = list(x); return sum(x) / len(x)

def main():
    dst = pathlib.Path(sys.argv[1]); res = {}
    for a in sys.argv[2:]:
        n, root = a.split("="); res[n] = assay(n, root, dst.parent)
    valid = [n for n, r in res.items() if r["judged_rate"] >= .8 and len(r["targets"]) >= 20]
    arms = ["incumbent", "challenger", "chance", "only_own_text", "only_same_file", "only_file_text", "only_same_crate"]
    get = lambda t, arm, k: t["chance"][k] if arm == "chance" else t["R"][arm][k]
    summary = {"valid": valid, "corpora": {}, "pooled": {}}
    for n, r in res.items():
        T = r["targets"]
        c = {k: r[k] for k in ("judged_rate", "oracle_calls", "funnel", "list_len", "rows_not_function")}
        if T:
            c.update(n=len(T), clusters=len({t["cluster"] for t in T}), no_owner=sum(not t["owner"] for t in T),
                     median_rows=sorted(t["rows"] for t in T)[len(T) // 2],
                     by_path=mean(t["top_decided_by_path"] for t in T),
                     worse=mean(get(t, "challenger", 20) < get(t, "incumbent", 20) for t in T),
                     better=mean(get(t, "challenger", 20) > get(t, "incumbent", 20) for t in T),
                     R={arm: {k: round(mean(get(t, arm, k) for t in T), 4) for k in KS} for arm in arms})
        summary["corpora"][n] = c
    if valid:
        summary["pooled"]["R"] = {arm: {k: round(mean(summary["corpora"][n]["R"][arm][k] for n in valid), 4) for k in KS} for arm in arms}
        rng, draws = random.Random(1), []
        groups = {}
        for n in valid:
            g = collections.defaultdict(list)
            for t in res[n]["targets"]: g[t["cluster"]].append(get(t, "challenger", 20) - get(t, "incumbent", 20))
            groups[n] = [g[k] for k in sorted(g)]
        for _ in range(2000):
            ms = []
            for n in valid:
                pick = [x for c in rng.choices(groups[n], k=len(groups[n])) for x in c]
                ms.append(mean(pick))
            draws.append(mean(ms))
        draws.sort()
        summary["pooled"]["gain20"] = round(summary["pooled"]["R"]["challenger"][20] - summary["pooled"]["R"]["incumbent"][20], 4)
        summary["pooled"]["gain20_ci95"] = [round(draws[50], 4), round(draws[1949], 4)]
        summary["worst_gain20"] = min((round(summary["corpora"][n]["R"]["challenger"][20] - summary["corpora"][n]["R"]["incumbent"][20], 4), n) for n in valid)
    json.dump(summary, open(dst, "w"), indent=1)
    json.dump({n: r["targets"] for n, r in res.items()}, open(str(dst) + ".targets", "w"))
    print(json.dumps(summary, indent=1))

if __name__ == "__main__": main()
