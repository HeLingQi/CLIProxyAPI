//go:build ignore

// Generate a golden offline snapshot with the unmodified Go implementation.
package main

import (
	"context"
	"github.com/MoeForge/moego/json"
	"github.com/router-for-me/CLIProxyAPI/v8/internal/kvstore"
	"github.com/router-for-me/CLIProxyAPI/v8/internal/pricing"
	"github.com/router-for-me/CLIProxyAPI/v8/internal/usagehistory"
	"github.com/router-for-me/CLIProxyAPI/v8/sdk/cliproxy/usage"
	"os"
	"time"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}
func main() {
	ctx := context.Background()
	check(kvstore.ConfigureLocal(true, os.Args[1]))
	catalog, err := pricing.NewCatalog(ctx)
	check(err)
	state, err := catalog.Upsert(ctx, 0, pricing.ModelConfig{Provider: "openai", Model: "fixture", BasePrices: pricing.BasePrices{Input: 1234567, Output: 5000000}})
	check(err)
	h := usagehistory.New(nil, catalog)
	for i := 0; i < 2; i++ {
		h.HandleUsage(ctx, usage.Record{RequestedAt: time.Date(2026, 12, 18+i, 0, 0, 0, 0, time.UTC), Provider: "openai", Model: "fixture", APIKey: "synthetic-testing-key-only", Detail: usage.Detail{InputTokens: 10, OutputTokens: 5, TotalTokens: 15}})
	}
	check(h.Flush(ctx))
	summary, err := h.Summary(ctx, usagehistory.DateRange{From: "2026-12-17", To: "2026-12-19"})
	check(err)
	events, err := h.Events(ctx, usagehistory.EventsQuery{})
	check(err)
	check(h.Close(ctx))
	check(kvstore.ShutdownLocal())
	b, err := json.Marshal([]any{summary, events, state})
	check(err)
	check(os.WriteFile(os.Args[2], b, 0600))
}
