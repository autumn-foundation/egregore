#!/usr/bin/env python3
"""NON-PRODUCTION: classify v2 resolved false positives by call-site syntax in the caller span.
usage: fp_class.py <repo_root> <graph.jsonl> <index.scip>"""
import sys, os, re, collections
here = os.path.dirname(os.path.abspath(__file__))
src = open(os.path.join(here, "assay_v2.py")).read()
src = src.replace('    json.dump(result, open(out, "w"), indent=1, sort_keys=True)', '    globals()["G"] = locals()\n    return')
root = sys.argv[1]; sys.argv = sys.argv[:4] + ["/dev/null"]
g = {"__name__": "c"}; exec(src, g); g["main"]()
L = g["G"]; nodes = L["nodes"]; oracle = L["oracle"]
c = collections.Counter()
for s, t in L["eg_res"] - oracle:
    a = nodes[s]; name = re.split(r"::|\.", nodes[t]["name"])[-1]
    body = open(f"{root}/{a['repo_relative_path']}", "rb").read()[a["span"]["start_byte"]:a["span"]["end_byte"]].decode("utf-8", "replace")
    selfm = re.search(r"\bself\s*\.\s*" + re.escape(name) + r"\s*\(", body)
    meth = re.search(r"\.\s*" + re.escape(name) + r"\s*(\(|::<)", body)
    path = re.search(r"::\s*" + re.escape(name) + r"\s*(\(|::<)", body)
    c["self.method" if selfm else "x.method (non-self receiver)" if meth else "path call" if path else "bare/other"] += 1
print(dict(c), "total", sum(c.values()))
