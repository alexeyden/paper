# M5 provider implementation and validation

Validated on 2026-11-30 with isolated XDG state and loopback provider and issuer fixtures. Live sign-in and inference are pending an authorized ChatGPT account and provider credentials.

## Running Paper

Paper retains DeepSeek Flash as the default. Set `DEEPSEEK_API_KEY` or `OPENAI_API_KEY` in the daemon environment, or use `paper auth login deepseek` or `paper auth login openai --mode api-key` to enter a masked key. `paper doctor` reports the daemon’s provider and account status.

```sh
paper -p "Inspect this workspace" --provider openai --model gpt-5.4 --auth api-key
paper auth login openai
paper auth status
paper -p "Inspect this workspace" --provider openai --model MODEL --auth chatgpt-plan --account ACCOUNT
```

Open the authorization URL printed by `paper auth login openai` in a browser. Use the model and account available to that sign-in. Use `paper auth login openai --account ACCOUNT` to renew an existing registration and `paper auth logout openai --account ACCOUNT` to sign out. Paper keeps its credentials in its own XDG configuration directory.

In a sheet, `/model` opens the picker. Ctrl+O opens it without changing the composer or pending question. `/model openai/gpt-5.4` changes the model in an idle session. `/auth` shows account status. The picker also displays billing mode and sends the selected account and mode when they apply.

```toml
[routes]
bulk = "deepseek/deepseek-flash"
planning_review = "openai/gpt-5.4"

[pricing."openai/gpt-5.4"]
as_of = "2026-11-30"
input_usd_per_million = 2.50
cached_input_usd_per_million = 0.25
output_usd_per_million = 15.00
```

Choose a configured route via `--task-class planning-review` or `/model task planning-review`. Children use the configured bulk route when available. Explicit model choices take precedence. Pricing entries are optional and estimate token charges at a single rate. The example uses standard GPT-5.4 rates through 272,000 input tokens. OpenAI lists higher rates beyond that threshold and DeepSeek lists different peak and off-peak rates. Paper records the rate date alongside each estimate and reports token usage for ChatGPT plan requests. [OpenAI GPT-5.4](https://developers.openai.com/api/docs/models/gpt-5.4) · [DeepSeek models and pricing](https://api-docs.deepseek.com/quick_start/pricing/)

## Fixture coverage

| Area | Evidence |
| --- | --- |
| Provider routing and recovery | Two endpoints receive different sessions from one daemon. An OpenAI turn edits a file, waits for a question, and resumes after a crash and a changed daemon default. A legacy-format DeepSeek session stays on DeepSeek. |
| Responses replay | Fragmented input includes multibyte text and interleaved calls. The retried request carries ordered reasoning, function-call items, and matching results. The journal records one edit. Replay data is absent from attached RPC history. |
| Failure handling | The incomplete-stream test preserves visible text, reports a typed error, and dispatches zero unfinished calls. The legacy suite covers 400, 429, idle timeout, cancellation, and goal and compaction accounting. |
| Delegation | A GPT parent receives the report from a DeepSeek child with zero tool grants on its configured bulk route. |
| Credential handling | A key saved after startup takes effect in the running daemon. Tests check owner-only persistence, redacted output, and loss of access after logout. |
| Sign in with ChatGPT | The loopback issuer checks registration, PKCE, RS256 signatures, audience, issuer, nonce, expiry, missing plan scope, denial and cancellation. Concurrent refresh callers reuse one rotation. Revocation uses the latest refresh token. |
| Plan request shape | The serialized plan request groups client functions under a namespace. Both request types use an input array, streaming, and stateless Responses history. Optional tool arguments stay optional. |

The locked workspace suite passed 84 tests, including 54 daemon integration tests. The locked all-targets build, formatting check, and six Veter host replay checks passed. The replay used the pinned revision `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1`.

## Live release acceptance

| Mode | Live evidence |
| --- | --- |
| DeepSeek API key | Unverified. The fixture checks `deepseek-flash` routing, streamed tools and restart replay. |
| OpenAI API key | Unverified. The fixture validates the Responses contract with `gpt-fixture`. The live model must be available to the selected key. |
| ChatGPT plan | Unverified. Public documentation covers locally hosted open-source apps and dynamic registration. Paper still needs a successful live registration, account-visible catalog, tool round, continuation, refresh and revocation. [Registration and sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in) · [Models and inference](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference) · [Preview requirements](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations) |

Catalog results supply selectable IDs. Capability-specific validation still depends on configured context windows and the selected provider’s request validation. Paper uses each model’s default reasoning effort. The local issuer and separate request-shape fixture cover the plan protocol components. A full plan inference run remains part of live acceptance.
