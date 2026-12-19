//go:build ignore

// Payload rule oracle: runs a JSON corpus through Go's payload rules and prints the outputs.
package main

import (
	"encoding/json"
	"net/http"
	"os"

	"github.com/router-for-me/CLIProxyAPI/v8/internal/config"
	"github.com/router-for-me/CLIProxyAPI/v8/internal/runtime/executor/helps"
)

type testCase struct {
	Name      string            `json:"name"`
	Config    string            `json:"config"`
	Model     string            `json:"model"`
	Requested string            `json:"requested"`
	Protocol  string            `json:"protocol"`
	From      string            `json:"from"`
	Headers   map[string]string `json:"headers,omitempty"`
	Original  json.RawMessage   `json:"original,omitempty"` // defaults to Body
	Body      json.RawMessage   `json:"body"`
	Output    any               `json:"output"`
}

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func main() {
	raw, err := os.ReadFile(os.Args[1])
	check(err)
	var cases []testCase
	check(json.Unmarshal(raw, &cases))
	for i := range cases {
		c := &cases[i]
		cfg, errParse := config.ParseConfigBytes([]byte(c.Config))
		if errParse != nil {
			c.Output = map[string]bool{"config_error": true}
			continue
		}
		headers := http.Header{}
		for k, v := range c.Headers {
			headers.Set(k, v)
		}
		original := c.Original
		if len(original) == 0 {
			original = c.Body
		}
		c.Output = json.RawMessage(helps.ApplyPayloadConfigWithRequest(cfg, c.Model, c.Protocol, c.From, "", c.Body, original, c.Requested, "/v1/chat/completions", headers))
	}
	// One case per line keeps the golden file small and diffable.
	for i := range cases {
		line, errEncode := json.Marshal(cases[i])
		check(errEncode)
		sep := ","
		if i == 0 {
			sep = "["
		}
		os.Stdout.WriteString(sep + "\n" + string(line))
	}
	os.Stdout.WriteString("\n]\n")
}
