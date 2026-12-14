# When to use `explore`

Keep `read` and `grep` for single calls. Use `explore` when the next read depends on search results or when only a subset of matches matters. In this replay, tracing implementations took one fewer model request and 43% fewer tokens with `explore`. Filtering repository-wide results saved 14% of tokens but no requests. Monty added about 12 ms of local work per task.

## Results

The table shows medians across six runs per strategy on Apple silicon with a debug build and Monty 1.7.0. Success counts exact answers.

| Workload | Strategy | Total tokens | Model round trips | Elapsed ms | Success |
| --- | --- | ---: | ---: | ---: | ---: |
| Read a known file | `read` | 5181 | 2 | 13.80 | 6/6 |
| Read a known file | `explore` | 5216.5 | 2 | 25.16 | 6/6 |
| Find a symbol definition | Ranked `grep` | 5197 | 2 | 200.73 | 6/6 |
| Find a symbol definition | `explore` | 5199 | 2 | 213.21 | 6/6 |
| Trace 12 implementations | `grep` and parallel `read` calls | 10222 | 3 | 18.48 | 6/6 |
| Trace 12 implementations | `explore` | 5832 | 2 | 30.11 | 6/6 |
| Compare retry limits across 60 files | `grep` | 6244 | 2 | 15.30 | 6/6 |
| Compare retry limits across 60 files | `explore` | 5371 | 2 | 28.11 | 6/6 |

[The benchmark](explore_benchmark.py) creates one temporary repository and alternates the strategy order. Each run opens a fresh ACP session with the same tool catalog. A local scripted model chooses calls and derives its answer from actual tool results. The trace batches the direct reads into one model response.

Each request to the model counts as a round trip, including the final answer request. Token counts use `o200k_base` on compact JSON for every request body and assistant response delta. They include schemas, repeated context, and source metadata. They are estimates of provider usage. Temporary paths and observation IDs vary.

Elapsed time covers session creation through the final answer, excluding process startup and token counting. The replay measures neither live inference latency nor a model's ability to write correct scripts. Test those before replacing direct tools.

## Workspace limits

The trace needs 13 host calls, more than MCP's eight. `explore` allows 32 so one search can feed up to 31 reads. Its 64 KiB text budget accommodates a normal 50 KiB read with room for JSON and observation headers. Escaping can still put a selection over the limit. MCP keeps its 16 KiB result limit. Both modes use the same cancellation, time, and memory limits.

Only the selected JSON and read metadata reach the model. The ranges describe what the script read, not how much it returned. Search hits carry no edit revision. Return an image read directly to attach one image. Use `read` for files outside the workspace.

## Reproduce the comparison

Place the pinned Monty executable beside `cupel-acp` as `target/debug/cupel-monty-1.7.0`. Run these commands from the repository root:

```sh
	cargo build --locked -p cupel-acp
	uv run --no-project --with tiktoken==0.14.0 python crates/cupel-acp/examples/explore_benchmark.py target/debug/cupel-acp
```
