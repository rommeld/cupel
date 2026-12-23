# TUI startup benchmark

Build the release binary and run the benchmark on an idle machine:

```sh
	cargo build --locked --release -p cupel-tui
	python3 packaging/benchmark-tui-startup.py target/release/cupel
```

The benchmark uses a 120×35 PTY and a temporary, already trusted project. It uses no real credentials or external services. Each case runs once to warm caches, then runs 20 times. The large history contains 433 transcripts totaling about 244 MiB. The MCP fixture delays discovery by 1.25 seconds. The stalled Ollama fixture delays its reply by 400 ms.

- **Editor** measures process launch to the first paint of an unsubmitted marker. The probe types the marker only after bracketed paste is enabled and the PTY has echo and canonical input disabled.
- **Request** measures process launch to the first request parsed by the local inference fixture. The fixture checks the tool schema and the configured skill in the request.
- **Submit to request** measures the wait after pressing Enter as soon as the marker appears.

Use `--check` to run a separate regression check that gates MCP discovery until the editor accepts text and shows the submitted prompt waiting. It also checks that the editor can quit without waiting for discovery.

## macOS arm64 results

Release build on Mac16,8, macOS 27.3.1. All times are in milliseconds. Each cell reports the median and p95.

| Case | Editor | Request | Submit to request |
| --- | ---: | ---: | ---: |
| Control | 20.5 / 23.6 | 22.1 / 25.0 | 1.6 / 1.9 |
| Large history | 15.5 / 20.6 | 17.3 / 22.1 | 1.5 / 1.9 |
| Delayed MCP | 24.7 / 27.5 | 1314.9 / 1320.3 | 1289.7 / 1293.9 |
| Large history and delayed MCP | 24.6 / 28.8 | 1311.7 / 1318.7 | 1285.0 / 1291.3 |
| Large history, delayed MCP, and stalled Ollama | 26.7 / 29.9 | 1313.1 / 1321.3 | 1287.7 / 1291.4 |

The release build did not meet the 15 ms median target. MCP still determines when the first request can start, but the editor accepts text before it completes. These runs used the local fixtures rather than live Linear and Entire servers.
