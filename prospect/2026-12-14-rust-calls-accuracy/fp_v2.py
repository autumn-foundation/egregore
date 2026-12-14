#!/usr/bin/env python3
"""NON-PRODUCTION: print false positives (resolved, not in oracle) and false negatives for one corpus.
usage: fp.py <repo_root> <graph.jsonl> <index.scip> [n]"""
import sys, os
here = os.path.dirname(os.path.abspath(__file__))
src = open(os.path.join(here, "assay_v2.py")).read()
src = src.replace('    json.dump(result, open(out, "w"), indent=1, sort_keys=True)', '    globals()["G"] = locals()\n    return')
n = int(sys.argv[4]) if len(sys.argv) > 4 else 40
sys.argv = sys.argv[:4] + ["/dev/null"]
g = {"__name__": "fp"}; exec(src, g); g["main"]()
L = g["G"]; nodes = L["nodes"]; oracle = L["oracle"]
def nm(i):
    x = nodes[i]; return f"{x['name']}@{x['repo_relative_path']}:{x['span']['start_line']}"
fp = sorted(L["eg_res"] - oracle); fn = sorted(oracle - L["eg_all"])
print(f"# resolved FP {len(fp)}  FN(any) {len(fn)}")
for s, t in fp[:n]: print("FP", nm(s), "->", nm(t))
for s, t in fn[:n]: print("FN", nm(s), "->", nm(t))
