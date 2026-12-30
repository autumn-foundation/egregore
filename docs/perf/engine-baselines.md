# `eg serve --engine`: instruction counts

What a feed batch, a claim and a tool answer cost the process that has the new
store open ([docs/cli/serve.md](../cli/serve.md#one-service---engine)).

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
for days in 7 28 112; do
  scripts/perf/engine-callgrind.py <corpus-dir> --days $days
done
scripts/perf/engine-callgrind.py <corpus-dir> --equivalence
```

The corpus is semver `9e60e4c` (its newest 200 commits), ripgrep `496a9db` (60)
and itoa `9339ca9` (60), with all blobs. The head of the script says what a day of the fleet
is, and what each column counts. `log_hour` is one hour of the log of an agent, with 12 kinds
of error that the store knows. `log_again` is the same text again.

| Store | Nodes, deleted ones too | Links | Repositories |
|---|---:|---:|---:|
| `d7`: 7 days | 10,206 | 24,305 | 4 |
| `d28` | 19,488 | 30,773 | 4 |
| `d112` | 56,616 | 56,645 | 4 |

Ir is of the whole process. Its threads in the background (the log of the
database, the runtime) add up to about 1.5 million that differ from run to run, so
read `views` and `links` for the small requests. Those two and `reads` do not
differ by more than 1%.

## Baseline (2026-12-30, trunk `534d95e`)

```text
size  request                  Ir       views        links   reads
d7    warm               16884907     1718845            0       0
d7    log_hour           20662385           0      8850464    4441
d7    log_again          25308417           0      8925427    4489
d7    span_hour           3244992           0        62104      30
d7    runs                3670367           0        15800       0
d7    posts               2246700           0        15615       0
d7    project             8583512           0       148473      70
d7    claim               2243440      862058         1643       5
d7    blast_claimed      12580254     1724258            0     296
d7    blast_other         5424403     1724250            0      36
d7    blast_file         77188310     1725178            0     846
d7    context             5930339     1724509            0       3
d7    symbol_at           4350751     1724250            0       0
d7    neighbors           4931423     1725947            0      12
d7    browse             26108298     1724294            0       0
d7    failures            6007943     1726765            0      63
d7    task                4764595     1724250            0       3
d7    hot_paths          94909252     1726070            0      30
d7    inspect            15785055     1724726            0       0
d7    fresh               3280257      862167            0       0
d28   warm               28331707     3222276            0       0
d28   log_hour           51722000           0     35312256   16537
d28   log_again          62381023           0     35254114   16585
d28   span_hour           3162161           0        62113      30
d28   runs                3395790           0        15800       0
d28   posts               2171186           0        15665       0
d28   project            34663627           0       575245     280
d28   claim               2984900     1614431         1628       5
d28   blast_claimed      18588344     3228200            0     650
d28   blast_other         6993650     3227942            0      36
d28   blast_file         79482698     3228862            0     846
d28   context             6456914     3233597            0       3
d28   symbol_at           5899772     3227934            0       0
d28   neighbors           6458485     3229737            0      12
d28   browse             44386923     3227942            0       0
d28   failures           11445451     3227946            0     243
d28   task                6273177     3228198            0       3
d28   hot_paths          97075124     3230650            0      30
d28   inspect            26917413     3228398            0       0
d28   fresh               4100253     1614220            0       0
d112  warm               72552083     9261278            0       0
d112  log_hour          188420015           0    148827711   64921
d112  log_again         224475565           0    150129611   64969
d112  span_hour           3370104           0        62115      30
d112  runs                5199203           0        15845       0
d112  posts               2140918           0        15643       0
d112  project           137010854           0      2306037    1120
d112  claim               7239894     4634849         1628       5
d112  blast_claimed      38588790     9267395            0    2073
d112  blast_other        13098793     9267116            0      36
d112  blast_file         84236570     9268060            0     846
d112  context            12570981     9269635            0       3
d112  symbol_at          12909174     9267112            0       0
d112  neighbors          12646698     9268923            0      12
d112  browse            118576888     9267120            0       0
d112  failures           34634161     9268024            0     967
d112  task               12366277     9267374            0       3
d112  hot_paths         102003535     9269844            0      30
d112  inspect            72227584     9267574            0       0
d112  fresh               7120362     4633556            0       0
```

- **`views` grows with the store.** `View::new` lists the repositories, and each
  answer does it twice: once for the tool and once for `freshness`. There are 4
  repositories. `MATCH (r:Repo) RETURN r` has no index to use, so the engine looks
  at every node ID of the store, of any label. At `d112` that is 73% of `neighbors`,
  71% of `blast_other`, 65% of `fresh` and 64% of `claim`.
- **`links` grows with the past of an error.** A log batch reads each link out of
  each kind of error in it, with the node at its end, to find those that the report
  no longer says. Nearly all of them go to an `ErrorHour`, one for each hour that the
  error ever had, and the feed drops those. At `d112` that is 79% of `log_hour`.
- `project` is the whole project file again, so its size is the work. `browse` and
  `inspect` count each label, and each count looks at every node too.
