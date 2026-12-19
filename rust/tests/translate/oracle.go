//go:build ignore

// Translation oracle: runs a JSON corpus through the Go translators and prints outputs.
package main

import (
	"context"
	"encoding/json"
	"os"

	codexchat "github.com/router-for-me/CLIProxyAPI/v8/internal/translator/codex/openai/chat-completions"
	responses "github.com/router-for-me/CLIProxyAPI/v8/internal/translator/openai/openai/responses"
)

type testCase struct {
	Name     string          `json:"name"`
	Kind     string          `json:"kind"`
	Model    string          `json:"model"`
	Stream   bool            `json:"stream"`
	Request  json.RawMessage `json:"request,omitempty"`
	Body     json.RawMessage `json:"body,omitempty"`
	Chunks   []string        `json:"chunks,omitempty"`
	Output   any             `json:"output"`
}

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func lines(out [][]byte) []string {
	res := []string{}
	for _, b := range out {
		res = append(res, string(b))
	}
	return res
}

func main() {
	raw, err := os.ReadFile(os.Args[1])
	check(err)
	var cases []testCase
	check(json.Unmarshal(raw, &cases))
	ctx := context.Background()
	for i := range cases {
		c := &cases[i]
		switch c.Kind {
		case "responses_to_chat_request":
			out, err := responses.ConvertOpenAIResponsesRequestToOpenAIChatCompletions(c.Model, c.Request, c.Stream)
			if err != nil {
				c.Output = map[string]string{"error": err.Error()}
			} else {
				c.Output = json.RawMessage(out)
			}
		case "chat_to_codex_request":
			out, err := codexchat.ConvertOpenAIRequestToCodex(c.Model, c.Request, c.Stream)
			if err != nil {
				c.Output = map[string]string{"error": err.Error()}
			} else {
				c.Output = json.RawMessage(out)
			}
		case "chat_to_responses_stream":
			translated, _ := responses.ConvertOpenAIResponsesRequestToOpenAIChatCompletions(c.Model, c.Request, true)
			var param any
			all := []string{}
			for _, chunk := range c.Chunks {
				all = append(all, lines(responses.ConvertOpenAIChatCompletionsResponseToOpenAIResponses(ctx, c.Model, c.Request, translated, []byte(chunk), &param))...)
			}
			c.Output = all
		case "chat_to_responses_nonstream":
			translated, _ := responses.ConvertOpenAIResponsesRequestToOpenAIChatCompletions(c.Model, c.Request, false)
			var param any
			c.Output = json.RawMessage(responses.ConvertOpenAIChatCompletionsResponseToOpenAIResponsesNonStream(ctx, c.Model, c.Request, translated, c.Body, &param))
		case "codex_to_chat_stream":
			translated, _ := codexchat.ConvertOpenAIRequestToCodex(c.Model, c.Request, true)
			var param any
			all := []string{}
			for _, chunk := range c.Chunks {
				all = append(all, lines(codexchat.ConvertCodexResponseToOpenAI(ctx, c.Model, c.Request, translated, []byte(chunk), &param))...)
			}
			c.Output = all
		case "codex_to_chat_nonstream":
			translated, _ := codexchat.ConvertOpenAIRequestToCodex(c.Model, c.Request, false)
			c.Output = json.RawMessage(codexchat.ConvertCodexResponseToOpenAINonStream(ctx, c.Model, c.Request, translated, c.Body, nil))
		default:
			panic("unknown kind " + c.Kind)
		}
	}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", " ")
	check(enc.Encode(cases))
}
