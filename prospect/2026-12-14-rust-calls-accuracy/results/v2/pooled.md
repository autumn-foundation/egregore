| corpus | oracle judged | eg resolved scored | oracle edges | P_res (tp/edges) | R all (tp/oracle) | control P | control R |
|---|---|---|---|---|---|---|---|
| regex | 0.975 | 0.833 | 9158 | 0.961 (3429/3569) | 0.813 (7442/9158) | 0.041 (9157/223864) | 1.000 |
| http | 0.990 | 0.951 | 1014 | 0.867 (436/503) | 0.718 (728/1014) | 0.107 (1014/9494) | 1.000 |
| bytes | 0.986 | 0.884 | 1098 | 0.912 (446/489) | 0.649 (713/1098) | 0.170 (1098/6473) | 1.000 |
| clap | 0.944 | 0.795 | 11185 | 0.790 (4080/5162) | 0.694 (7767/11185) | 0.126 (11185/88568) | 1.000 |

pooled over ['regex', 'http', 'bytes'] (excluded: ['clap']): P_res=0.9452 worst P_res=0.8668 R=0.7882 control P=0.0470 margin=0.8982
VERDICT: UNDETERMINED
