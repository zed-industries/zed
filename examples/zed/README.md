# Zed: read the route's own facts from the listing

- Upstream: `zed-industries/zed`, mapped at `1a3f9de4`
  (crates/settings_content/src/language_model.rs,
  crates/language_models/src/provider/open_ai_compatible.rs).
  Deliverables: `client/check.rs` (reference client for a Rust consumer) and
  `server/` (a listing item whose `describedby` carries the model-layer facts
  document `examples/facts/openai.gpt-6.1-sol.model.json` inline, contract H4).
- Integration point: where an OpenAI-compatible provider's model list is read into
  `OpenAiCompatibleAvailableModel` capabilities — facts
  `limit.context`/`limit.output` would feed the same capability fields, under
  explicit user settings (C4). Only the `describedby` extension is read; native
  listing members are untouched.
- Behavior: decode `describedby` data, verify size and sha256 over the exact bytes,
  read limits type-checked; any failure is a warning string and behavior is
  unchanged (C1-C5).
- Verification: the checker logic is exercised in TypeScript against the same
  fixture (`bun` twin in integrations/claude-code/client prints context 1050000
  for the equivalent listing); `check.rs` itself was not compiled in the spec
  repo (no cargo workspace here) — it uses only serde_json/base64/sha2, all
  already in Zed's dependency tree.
