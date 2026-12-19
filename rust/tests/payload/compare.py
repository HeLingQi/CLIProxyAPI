"""Compare Rust payload-rule output with the Go oracle: compare.py golden.json rust.json"""
import json, sys

go, rust = (json.load(open(p)) for p in sys.argv[1:3])
assert [c["name"] for c in go] == [c["name"] for c in rust], "case lists differ; regenerate golden.json"
bad = 0
for g, r in zip(go, rust):
    if g["output"] != r["output"]:  # key order and 1 vs 1.0 do not matter
        bad += 1
        print(f"FAIL {g['name']}:\n  go:   {json.dumps(g['output'])}\n  rust: {json.dumps(r['output'])}")
print(f"{len(go) - bad}/{len(go)} cases match Go's payload rules")
sys.exit(1 if bad else 0)
