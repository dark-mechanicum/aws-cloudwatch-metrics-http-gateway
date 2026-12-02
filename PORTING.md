# Port from TypeScript to Rust

Notes for reviewing the port of release 1.0.13 (commit `76d4df0`, TypeScript on Bun) to Rust.
The Rust binary replaces the TypeScript service completely; nothing calls it from JavaScript.

## Parity contract

- **Unit:** one HTTP request and its response, plus the `PutMetricData` requests that the buffered
  metrics turn into.
- **Must not differ:** status code, response body, `Content-Type` and CORS headers; which metrics
  reach CloudWatch, in which namespace, with which values.
- **May differ:** timing, HTTP framing (`Content-Length` instead of chunked), the wording of JSON
  syntax errors (it already differed between Node and Bun), log format, and the wire protocol the
  AWS SDK speaks to CloudWatch.

## Item correspondence

| TypeScript | Rust |
| --- | --- |
| `index.ts`: start-up, `PORT`, signals | `main.rs`: `main`, `run`, `port`, `listen`, `shutdown_signal`, `signal_handler` |
| `logger.ts`: pino, `DEBUG` | `main.rs`: `init_logging`, `log_levels` (`tracing`) |
| `metrics.ts`: `MetricsBuffer.add` | `buffer.rs`: `MetricsBuffer::add`; the default timestamp is set in `payload.rs`: `metric_timestamp` |
| `metrics.ts`: `MetricsBuffer.flush` | `buffer.rs`: `MetricsBuffer::flush`, `request` |
| `metrics.ts`: constructor interval, `destroy`, `METRICS_FLUSH_INTERVAL` | `buffer.rs`: `MetricsBuffer::new`, `flush_periodically`; `main.rs`: `flush_interval` |
| `server.ts`: `createServer`, router | `server.rs`: `serve`, `route` |
| `server.ts`: `handleMetrics`, `handleBatch`, `parseRequestBody` | `server.rs`: `accept_metrics`, `accept_batch`, `parse_json` |
| `server.ts`: `processMetrics` | `server.rs`: `buffer_payloads` |
| `server.ts`: `handleOptions`, `handleHealthCheck` | arms of `route` |
| `server.ts`: `reportError` | `server.rs`: `error_response` |
| `validator.ts`: the schemas and the `fastest-validator` library | `payload.rs`: `MetricsPayload::parse`, `Parser`, `UNITS`, `is_identifier`, `has_non_colon_character` |

The TypeScript project had no tests, so there is no test correspondence. The Rust tests are
described under Verification.

## Intended divergences

Found by the differential run below, or by the extra probes listed under Verification.

| Input | TypeScript | Rust | Why |
| --- | --- | --- | --- |
| Body that is not JSON | 400, V8 or JavaScriptCore wording | 400, `serde_json` wording | The text came from the JavaScript runtime |
| Number too large for a double (`1e999`), or nesting deeper than 128 | 400 from the validator | 400 from the JSON parser | `serde_json` rejects both while parsing |
| String with a lone surrogate escape (`"\ud800"`) | 202; the upload then failed | 400 | A Rust string cannot hold it |
| `Timestamp` that is neither RFC 3339 with an offset nor epoch milliseconds (`2024-05-06`, `2024-05-06T07:08:09`) | Sent if `Date` could parse it | 202, the metric is dropped with a warning | Only the two formats a JSON client normally produces are supported |
| `Timestamp` that cannot be parsed at all | 202; the whole CloudWatch request (up to 1000 metrics) was lost | 202; only that metric is dropped, with a warning | The failure happened while serializing the request, which cannot fail in Rust |
| Fractional `StorageResolution` (`60.5`) | Forwarded; CloudWatch rejects it | Truncated to `60` | The SDK field is an integer |
| `StatisticValues` members that are not numbers | Forwarded as they are | Left out | The SDK fields are numbers |
| Absolute-form request target (`GET http://host/healthcheck`) | 404 | Routed | `hyper` exposes the path either way |
| `PORT` that is not a number | Listened on a pipe of that name | Start-up error | |
| `METRICS_FLUSH_INTERVAL` with a suffix (`5000ms`) | 5000 | Default of 30000 | `parseInt` ignored trailing text |

Other differences that are part of the "may differ" list:

- Logs are still JSON lines on stdout with a `message` key and the same field names, but `level`
  is upper case (`INFO`) and `target` (the Rust module path) replaces `module`. With `DEBUG` set,
  metrics are printed in Rust debug notation.
- The Rust SDK talks to CloudWatch with Smithy RPC v2 CBOR, the JavaScript SDK used AWS Query.
- A flush sends at most 50 requests at a time (the JavaScript SDK also had 50 sockets), and the
  next interval starts when a flush has finished, so flushes never overlap.
- On shutdown an upload that is already running is finished. `process.exit` used to cut it off.
- Idle connections are closed after 30 seconds (5 seconds before).
- Timestamps keep sub-millisecond precision.

## Quirks kept intact

- Routes match the exact request target: a query string, a trailing slash or `HEAD` give 404,
  and a wrong method gives 404 as well, never 405.
- The namespace pattern `[^:].*` is not anchored, so `:abc` is accepted and only text made of
  colons is rejected.
- String lengths are counted in UTF-16 code units.
- `Unit` is required, and its error lists every allowed unit.
- A `null` inside an array is reported as `The '<array>' field is required.`, without an index.
- An invalid body root is reported with an empty field name: `The '' must be an Object.`
- An array that is too long is reported and its items are validated anyway.
- `/batch` answers 400 when any payload is invalid but still buffers the valid ones.
- `Timestamp` and `StatisticValues` are not validated. A false, `0`, empty or `null`
  `Timestamp` means the time the request was received.
- Bytes that are not valid UTF-8 are replaced, not rejected.
- Unknown fields are ignored, `null` equals absent, an empty `MetricData` is accepted.
- Metrics of a request that CloudWatch rejects are dropped after the SDK's own retries.
- Request bodies have no size limit.
- The default flush interval is 30000 ms. The README said 60000 and has been corrected.

## Follow-ups

Deliberately left out of the port, so that every difference above stays attributable to it:

- Anchor the namespace pattern; validate `Timestamp` and `StatisticValues` and answer 400.
- Run the container as a non-root user.

## Changes after the port

Made on 2026-12-01 to keep the gateway working under load. They replace what the sections
above say about the same subjects. The README describes them for users.

| Subject | At the time of the port | Now |
| --- | --- | --- |
| Request body size | No limit | `MAX_BODY_SIZE`, 1 MB by default; larger bodies get 413 |
| More than 1000 metrics in `MetricData` | 400 | Accepted; the buffer splits them into CloudWatch requests. The corpus case `1001 metrics` is marked `diverges` |
| A batch of 1000 metrics | Waited for the flush interval | Uploaded at once |
| Size of a CloudWatch request | Limited to 1000 metrics | Also limited to an estimated 1 MB |
| Memory | Not limited | `MEMORY_LIMIT`; requests that do not fit get 507 |
| A CloudWatch request that fails | Dropped after the 3 attempts of the SDK | Sent again up to 10 times with growing delays, each attempt limited by `CLOUDWATCH_REQUEST_TIMEOUT`. The retry quota of the SDK is switched off, so that an outage does not end the retries early |
| Upload log line | One per flush, counting every request it sent | One per flush interval, counting the requests CloudWatch accepted |
| Freed memory | Stayed with the process (glibc) | Returned to the system every 10 seconds with `malloc_trim` |

Measured in the Docker image on Linux arm64, 16 CPUs, with a local stand-in for CloudWatch:

- Without `malloc_trim`, twenty bursts that each filled a limit of 100 MB left the process at
  500 MB. With it the process peaked at 153 MB and was back below 20 MB after every burst.
- A parsed JSON body takes 19 to 31 times its size while it is parsed (`serde_json::Value`).
  The gateway sets 32 times the body size aside for every request it parses, which is what
  keeps requests that arrive together from using more memory than there is.
- In a container of 256 MB without swap, 32 clients sending requests of 1 MB each got the
  gateway killed for lack of memory at a limit of 40% of the container, and at 30% the
  process reached 240 MB. The default is therefore 25%, where it peaked at 146 MB.

Verified after these changes, on macOS arm64 (Rust 1.96.0) and in a Linux arm64 container
(nightly 1.102):

```
cargo clippy --all-targets --all-features   no warnings
cargo fmt --check                           clean
cargo test                                  107 passed: 97 unit, 9 process, 1 parity
```

The corpus replays 105 of its 107 cases. Lines, functions, regions and branches (66 of 66)
are covered 100% on both systems. 26 deliberate bugs were put into the new code one at a
time, and the tests failed for all of them.

## Verification

Run on 2026-12-01, macOS arm64 and Docker (Linux arm64), Rust 1.96.0.

```
cargo build --all-targets --all-features    ok
cargo clippy --all-targets --all-features   no warnings
cargo fmt --check                           clean
cargo test --all-features                   80 passed: 73 unit, 6 process, 1 parity
```

**Tests.** Unit tests sit next to each module (`src/tests.rs`, `src/*/tests.rs`). Their expected
validation messages are the recorded TypeScript ones. The HTTP tests go through `serve` on a
local socket, uploads go to a fake CloudWatch HTTP client. `tests/process.rs` runs the real
binary, including an upload over real HTTP to a local endpoint, and `tests/parity.rs` replays
the corpus (107 recorded cases: 106 replayed, 0 differences).

Coverage of the production code, measured with `cargo llvm-cov --branch` in a Linux container
(nightly 1.102). Lines, functions and regions were also measured on macOS (Rust 1.96), with the
same result:

| Lines | Functions | Branches | Regions |
| --- | --- | --- | --- |
| 100% | 100% | 100% (44 of 44) | 100% |

Installing the SIGTERM and SIGINT handlers panics instead of returning an error
(`signal_handler` in `main.rs`). The operating system only refuses signals that no process may
handle, so for these two a failure would be a bug in the program, and an error path for it
could never be tested. The panic itself is tested with SIGKILL.

As a check that the tests assert behaviour and do not only execute lines, 36 deliberate bugs
were put into the production code one at a time (limits, patterns, routing, flush and shutdown
logic, defaults). The unit tests failed for all 36.

**Differential run.** 108 requests (routing, accepted payloads, every validation rule, `/batch`)
were replayed against the TypeScript gateway, once on Node 26.12.1 and once on Bun 1.4.4, and
against the final Docker image, each with a fake CloudWatch endpoint that recorded the requests
it received (decoded from AWS Query and from CBOR into the same shape). Node and Bun differed
from each other in 6 responses, all of them JSON syntax error wording.

- Responses: 108 compared, 100 identical, 8 different. 7 are the two JSON parser rows of the
  table above (same status, different text) and 1 is the lone surrogate.
- CloudWatch requests: 108 cases compared (32 requests each side), 105 identical, 3 different:
  the two `Timestamp` rows and the fractional `StorageResolution`.

`tests/parity/corpus.json` is that recording without one case that the Node test client could
not express (`/healthcheck?`, checked by hand: 404 on both). `cargo test` replays it against the
real binary: 99 cases must match exactly, 7 are compared without the error text, and the lone
surrogate case is skipped.

**Extra probes**, both implementations side by side: raw request targets, chunked request
bodies, `Expect: 100-continue`, invalid UTF-8, a byte order mark, a 3 MB batch and deep nesting.
Differences are in the table above. Also checked on the Rust binary: SIGTERM flushes the buffer
and exits with 0, idle connections close after 30 s, extreme timestamps and numbers do not panic.

**Performance**, same load generator (32 keep-alive connections), same machine, Linux containers:

| | Published image (Bun) | Rust image |
| --- | --- | --- |
| Image size | 306 MB | 50.6 MB |
| Memory, idle | 44.5 MiB | 2.9 MiB |
| Memory after 100k `POST /metrics` | 217 MiB | 17.7 MiB |
| `POST /metrics`: p50 / p99 / max | 0.81 / 5.06 / 190 ms | 0.71 / 1.44 / 8.0 ms |
| `POST /batch` of 100 payloads: p50 / p99 / max | 5.27 / 115 / 1823 ms | 1.48 / 4.79 / 9.7 ms |
| Memory after a burst of 500k metrics | 1.0 GiB | 95 MiB |

The `/metrics` figures are limited by the load generator, not by the Rust server. Two allocator
experiments were measured and rejected: mimalloc used more memory (10 MiB idle, 235 MiB after
the burst), and `MALLOC_ARENA_MAX=2` made `/batch` ten times slower. The two glibc thresholds
set in the Dockerfile halved the memory kept after the burst (205 to 95 MiB) at equal latency.

Not verified: an upload that the real CloudWatch API accepts, and the release workflow. One
upload with invalid credentials was sent from the Docker image over HTTPS; CloudWatch rejected
it with `InvalidClientTokenId`, as expected.
