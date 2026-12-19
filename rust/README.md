# Rust migration — management milestone

Baseline: Go d82639bcf. Keep Go as the reference until protocol parity. Milestones: (1) offline migration and read-only management; (2) proxy core for openai-compatibility and Codex API-key upstreams: same-protocol Chat/Responses forwarding (stream and non-stream), routing strategies, retry rounds, Go cooldowns, usage and base-price cost recording. (3) Chat ⇄ Responses translation in both directions (stream and non-stream, tools, custom/apply_patch tools, reasoning, structured output, Codex tool-name shortening), checked case by case against the Go translators: `go run tests/translate/oracle.go tests/translate/cases.json > golden.json`, `cliproxy --translate-oracle tests/translate/cases.json > rust.json`, `python3 tests/translate/compare.py golden.json rust.json`. (4) Codex OAuth files from `oauth.auth-dir`: refresh 96h before expiry, rotation persisted atomically (0600, unknown fields kept), refresh on 401, Go header rules (Chatgpt-Account-Id, Originator). Never let Go and Rust refresh the same auth files at once: rotating refresh tokens would invalidate each other. (5a) Pricing writes (PUT/DELETE with revision checks, Go error codes, live catalog swap) and the pricing expression language, checked against Go on 155 cases: copy `tests/pricing/oracle_test.go` into `internal/pricing/` temporarily, run `PRICING_CASES=... PRICING_GOLDEN=... go test ./internal/pricing -run TestRustPricingOracle`, then `cliproxy --pricing-oracle tests/pricing/cases.json` and `tests/pricing/compare.py`. BaseLLM price sync is not ported yet. (5b) Hot reload every 2s on config change, auth-dir file set change, or an externally replaced auth token; cooldowns survive, invalid config keeps the previous one, management key and allow-remote reload too. Listener address and TLS need a restart. (6) Session affinity (explicit client session signals in Go priority order, else first-message hash; per model, TTL, survives reloads; LCP matching not ported), Go-filtered response header passthrough, and non-stream keepalive newlines with upstream cancel on disconnect. (7a) request-scoped-errors per group or key (status + substring/regex, stop/continue with optional cooldown; invalid regexes skipped as in Go). Not yet ported: payload rules, BaseLLM price sync, config write API, other providers, WebSockets, SIWC, plugins/Home.

1. Import a trusted, consistent, offline copy of Go's local bbolt `cpa_kv` bucket. Preserve UTC daily and per-key counters, events and price revisions without recomputing bills. Reject invalid input and nonempty destinations. Never copy credentials, leases or unrelated KV entries.
2. Serve authenticated v8 usage summary, events and pricing reads and an embedded Vue dashboard. Support v8 and legacy listener and management keys. Do not silently enable external management. Do not modify the source YAML or bbolt file.
3. Compare a Go-generated fixture against SQLite and HTTP results. Test access control, rollback and static release in an empty directory. Do not deploy until parity.

Future gates: configuration writes and pricing expression parity; credential and OAuth migration; provider routing, streaming and WebSockets; remaining management, SDK, plugin and Home compatibility; differential tests and rollback rehearsal.

## Build and run

```sh
(cd web && npm ci && npm run build)   # Vue panel -> web/dist, embedded at compile time
cargo test --release --target x86_64-unknown-linux-musl --locked
cargo build --release --target x86_64-unknown-linux-musl --locked
./cliproxy --config config.yaml --import-bbolt /path/to/offline-copy/kv.db   # once, into config.sqlite3
./cliproxy --config config.yaml                                              # serves /management.html
```

Parity check against Go (from `rust/`: `go run tests/fixture.go kv.db golden.json`), then
`python3 tests/check.py target/x86_64-unknown-linux-musl/release/cliproxy kv.db golden.json`.
