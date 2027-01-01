# `eg embed`

Makes the vectors of a store, and changes the model that makes them (ADR
[vectors-in-the-store](../adr/vectors-in-the-store.md)).

```sh
eg embed --data-dir .egregore
eg embed --data-dir .egregore --embed-model BAAI/bge-small-en-v1.5
OPENAI_API_KEY=... eg embed --data-dir .egregore --embed-model openai:text-embedding-3-small
```

Each function, type, decision, failure and observation gets a vector for each text that it
ever had. Then:

- [`eg query drift`](query.md#eg-query-drift) and [`drift-reach`](drift-reach.md) say which
  symbols changed their meaning, and in which commit. `context`, `subsystem`, `deltas`,
  `changes` and `lifeline` show the same changes.
- `eg query semantic`, `similar`, `semantic-context` and `semantic-memory` use these vectors.

## The model

| `--embed-model` | Where it runs |
|---|---|
| `minishlab/blink-code-16M-int8` | This machine. The default: 256 numbers, 18 MB, one core |
| `<owner>/<name>` | This machine, with the files of the Hugging Face Hub. The first use downloads them |
| `openai:<model>` | `OpenAI`, such as `openai:text-embedding-3-small` with 1,536 numbers |
| `openai:<model>` with `--embed-url` | Another server with the same API, such as Ollama, vLLM or LM Studio |

> **A model behind an API gets your code.** `openai:` sends the source of each function and
> type, its history, and the text of the claims of agents to that server. The command says so
> on stderr. No model is chosen without a flag, and `egregore.toml` cannot name one.
>
> An `eg query` sends only your question. It leaves out a record without a vector, and `similar`
> answers `anchor_not_embedded` for one.

Without `--embed-model`, the command uses the model of the vectors that the store has.

| Flag | Meaning |
|---|---|
| `--data-dir <DIR>` | The store |
| `--embed-model <MODEL>` | See above |
| `--embed-url <URL>` | The address of a server, such as `http://127.0.0.1:11434/v1` |
| `--embed-dimensions <N>` | Shorter vectors, for a model behind an API that can make them. They take less memory |
| `--format json\|text` | The report |

| Variable | Meaning |
|---|---|
| `OPENAI_API_KEY` | The key for `OpenAI`. No other server gets it |
| `EGREGORE_EMBED_URL` | The address of your server, for each command that must embed a question |
| `EGREGORE_EMBED_API_KEY` | The key for that server. It goes over https, or to this machine, and never over plain http |

## To change the model

Run the command with the other model. It tries the new model first, so a wrong key or name
leaves the vectors as they are. Then every text gets a new vector, and no answer mixes the two
models. Until that is done, the drift lanes say `no_vectors`.

A store can have vectors of eight widths in its life. Two models with the same width count
once. For a ninth, make a new store with [`eg init`](init.md).

When the files of a local model change, a search stops and asks for another `eg embed`, because
old and new vectors do not compare.

## Later

`eg init` and [`eg refresh`](refresh.md) give new code its vectors when the store has some. So
do [`eg serve --embed`](serve.md) and the watch. Another run of `eg embed` sends nothing twice,
and goes on where one stopped.

## The report

```json
{"ok":true,"embedding_model":{"provider":"openai","name":"text-embedding-3-small","version":"0.1.0","dim":1536,"content_hash":"unknown"},"swapped":true,"symbols":9614,"claims":12,"versions_written":14186,"texts_embedded":12269}
```

`symbols` and `claims` are those of now. `versions_written` counts the history too, and
`texts_embedded` counts a text that came twice once. `content_hash` is `unknown` for a model
behind an API, because the server does not say when it changes the model.

Exit codes: `0`, and `1` when the store is not there, is open elsewhere, or the model does not
work.

## Scores of another model

The verdicts of a search (`confident`, `weak`, `abstain`) are measured for the default model. With
another one the verdict is `uncalibrated` and `selection_threshold` is `null`: the order of the
rows is right, and nobody has measured what a score means.
