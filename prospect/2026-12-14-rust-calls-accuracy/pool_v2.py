#!/usr/bin/env python3
"""NON-PRODUCTION v2: pool per-corpus results and apply the PREREG.md verdict rule verbatim."""
import json, sys, os
rows = [(os.path.basename(p).split(".result")[0], json.load(open(p))) for p in sys.argv[1:]]
valid = [(n, r) for n, r in rows if r["oracle_judged_rate"] >= 0.80 and r["egregore_resolved_scored_rate"] >= 0.80]
def tot(rs, k, f): return sum(r[k][f] for _, r in rs)
print("| corpus | oracle judged | eg resolved scored | oracle edges | P_res (tp/edges) | R all (tp/oracle) | control P | control R |")
print("|---|---|---|---|---|---|---|---|")
for n, r in rows:
    e, a, c = r["egregore_resolved"], r["egregore_all_symbol_calls"], r["control_name_match"]
    print(f"| {n} | {r['oracle_judged_rate']:.3f} | {r['egregore_resolved_scored_rate']:.3f} | {r['oracle_edges']} | {e['precision']:.3f} ({e['tp']}/{e['edges']}) | {a['recall']:.3f} ({a['tp']}/{r['oracle_edges']}) | {c['precision']:.3f} ({c['tp']}/{c['edges']}) | {c['recall']:.3f} |")
O = sum(r["oracle_edges"] for _, r in valid)
P = tot(valid, "egregore_resolved", "tp") / tot(valid, "egregore_resolved", "edges")
R = tot(valid, "egregore_all_symbol_calls", "tp") / O
CP = tot(valid, "control_name_match", "tp") / tot(valid, "control_name_match", "edges")
worst = min(r["egregore_resolved"]["precision"] for _, r in valid)
excluded = [n for n, r in rows if not (r["oracle_judged_rate"] >= 0.80 and r["egregore_resolved_scored_rate"] >= 0.80)]
print(f"\npooled over {[n for n,_ in valid]} (excluded: {excluded}): P_res={P:.4f} worst P_res={worst:.4f} R={R:.4f} control P={CP:.4f} margin={P-CP:.4f}")
yes = P >= 0.95 and worst >= 0.90 and R >= 0.60 and P - CP >= 0.05
no = P < 0.90 or worst < 0.80 or R < 0.40 or P <= CP
v = "UNDETERMINED" if len(excluded) > 1 else ("YES" if yes else "NO" if no else "UNDETERMINED")
print("VERDICT:", v)
