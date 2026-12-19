import json, sys
go, rust = (json.load(open(p)) for p in sys.argv[1:3])
bad = [(g["expression"], g["inputs"], g["output"], r["output"]) for g, r in zip(go, rust) if g["output"] != r["output"]]
for b in bad[:15]:
    print("FAIL", b)
print(f"{len(go) - len(bad)}/{len(go)} expression cases match Go")
sys.exit(1 if bad else 0)
