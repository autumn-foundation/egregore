| corpus | oracle judged | eg resolved scored | oracle edges | P_res (tp/edges) | R all (tp/oracle) | control P | control R |
|---|---|---|---|---|---|---|---|
| regex | 0.975 | 0.834 | 9158 | 0.992 (2709/2731) | 0.813 (7442/9158) | 0.041 (9157/223864) | 1.000 |
| http | 0.990 | 0.939 | 1014 | 0.992 (365/368) | 0.718 (728/1014) | 0.107 (1014/9494) | 1.000 |
| bytes | 0.986 | 0.824 | 1098 | 0.993 (284/286) | 0.649 (713/1098) | 0.170 (1098/6473) | 1.000 |
| clap | 0.944 | 0.688 | 11185 | 0.998 (1289/1291) | 0.694 (7767/11185) | 0.126 (11185/88568) | 1.000 |

pooled over ['regex', 'http', 'bytes'] (excluded: ['clap']): P_res=0.9920 worst P_res=0.9918 R=0.7882 control P=0.0470 margin=0.9450
VERDICT: YES
