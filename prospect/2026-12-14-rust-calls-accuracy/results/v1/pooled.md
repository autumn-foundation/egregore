| corpus | map-fail | oracle edges | P_res (tp/edges) | R all (tp/oracle) | control P | control R |
|---|---|---|---|---|---|---|
| semver | 0.060 | 203 | 0.993 (141/142) | 0.852 (173/203) | 0.462 (203/439) | 1.000 |
| aho-corasick | 0.089 | 1117 | 0.751 (416/554) | 0.731 (817/1117) | 0.096 (1117/11653) | 1.000 |
| json | 0.114 | 1228 | 0.563 (515/915) | 0.650 (798/1228) | 0.144 (1214/8427) | 0.989 |
| ripgrep | 0.268 | 5768 | 0.877 (2027/2311) | 0.763 (4400/5768) | 0.062 (5756/92847) | 0.998 |

pooled over ['semver', 'aho-corasick'] (excluded: ['json', 'ripgrep']): P_res=0.8003 worst P_res=0.7509 R=0.7500 control P=0.1092 margin=0.6911
VERDICT: UNDETERMINED
