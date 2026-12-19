"""Compare Rust translator output with the Go oracle: compare.py golden.json rust.json"""
import json, sys

def merge_custom_deltas(events):
    """Rust sends a freeform tool input as one delta (documented shortcut); merge Go's fragments to compare the rest."""
    out = []
    for e in events:
        if isinstance(e, dict) and e.get("type") == "response.custom_tool_call_input.delta" and out and out[-1].get("type") == e["type"] and out[-1].get("item_id") == e.get("item_id"):
            out[-1]["delta"] += e["delta"]
            continue
        out.append(e)
    for i, e in enumerate(out):
        if isinstance(e, dict) and "sequence_number" in e:
            e["sequence_number"] = i + 1
    return out

def norm(o):
    if isinstance(o, list):
        out = []
        for x in o:
            if isinstance(x, str):
                data = [l[5:].strip() for l in x.splitlines() if l.startswith("data:")] or [x]
                out.append(json.loads(data[0]))
            else:
                out.append(x)
        return merge_custom_deltas(out)
    return o

def diff(a, b, path="$"):
    if type(a) != type(b):
        return f"{path}: go={json.dumps(a)[:200]} rust={json.dumps(b)[:200]}"
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                return f"{path}.{k}: go={json.dumps(a.get(k,'<missing>'))[:200]} rust={json.dumps(b.get(k,'<missing>'))[:200]}"
            d = diff(a[k], b[k], f"{path}.{k}")
            if d: return d
    elif isinstance(a, list):
        for i, (x, y) in enumerate(zip(a, b)):
            d = diff(x, y, f"{path}[{i}]")
            if d: return d
        if len(a) != len(b):
            return f"{path}: go has {len(a)} items, rust {len(b)}; extra={json.dumps((a if len(a)>len(b) else b)[min(len(a),len(b))])[:300]}"
    elif isinstance(a, str) and a != b:
        try:
            if json.loads(a) == json.loads(b):
                return None
        except ValueError:
            pass
        return f"{path}: go={json.dumps(a)[:200]} rust={json.dumps(b)[:200]}"
    elif a != b:
        return f"{path}: go={json.dumps(a)[:200]} rust={json.dumps(b)[:200]}"
    return None

go, rust = (json.load(open(p)) for p in sys.argv[1:3])
bad = 0
for g, r in zip(go, rust):
    d = diff(norm(g["output"]), norm(r["output"]))
    if d:
        bad += 1
        print(f"FAIL {g['name']}: {d}")
print(f"{len(go) - bad}/{len(go)} cases match the Go translators")
sys.exit(1 if bad else 0)
