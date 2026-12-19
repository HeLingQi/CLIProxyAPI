package pricing

// Copied into internal/pricing only while generating golden data for the Rust port.

import (
	"encoding/json"
	"os"
	"testing"
	"time"
)

func TestRustPricingOracle(t *testing.T) {
	path := os.Getenv("PRICING_CASES")
	if path == "" {
		t.Skip("PRICING_CASES not set")
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var cases []map[string]any
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatal(err)
	}
	for _, c := range cases {
		in, _ := c["inputs"].(map[string]any)
		n := func(k string) int64 { v, _ := in[k].(float64); return int64(v) }
		ctx := expressionContext{UncachedInput: n("p"), CacheReadInput: n("cr"), CacheWriteInput: n("cc"), CacheWrite1h: n("cc1h"),
			CacheWrite12h: n("cc12h"), Output: n("c"), AudioInput: n("ai"), AudioOutput: n("ao"), InputLength: n("len"), ImageCount: n("image_count")}
		ctx.Thinking, _ = in["thinking"].(bool)
		if at, ok := in["at"].(string); ok {
			ctx.At, _ = time.Parse(time.RFC3339, at)
		}
		expr, errCompile := compileExpression(c["expression"].(string))
		if errCompile != nil {
			c["output"] = map[string]any{"compile_error": true}
			continue
		}
		result, errEval := expr.Evaluate(ctx)
		if errEval != nil {
			c["output"] = map[string]any{"eval_error": true}
			continue
		}
		c["output"] = map[string]any{"usd_micros": result.USDMicros, "tier": result.Tier}
	}
	out, _ := json.MarshalIndent(cases, "", " ")
	if err := os.WriteFile(os.Getenv("PRICING_GOLDEN"), out, 0o644); err != nil {
		t.Fatal(err)
	}
}
