# Zed Documentation Guidelines

## Publishing and backports

Before proposing a docs backport or publishing, read
`script/trigger-docs-build` and `.github/workflows/deploy_docs.yml`.

Create one docs PR against `main` by default. The deployment workflow's
`channel` selects the published site; `checkout_ref` independently selects
the content. Public docs can use `channel=stable` with an approved main
commit. Create a release-branch backport only when requested.

In `trigger-docs-build`, `--from-main` selects the workflow implementation;
the script still checks out the released channel branch. Verify both
workflow inputs before publishing.

## Documentation system and formatting

The docs use [mdBook](https://rust-lang.github.io/mdBook/). Content lives in
`docs/src/`, the table of contents in `docs/src/SUMMARY.md`, and build configuration
in `docs/book.toml`.

When adding or moving pages, update `SUMMARY.md` with corresponding content:

- Chapter links: `[Title](./path/to/file.md)`.
- Nesting: two spaces per level.
- Section separators: `---`.
- Draft chapters: `[Title]()` for pages not yet written.

Format only the Markdown files you change, then check them with Prettier.
`docs/.prettierrc` sets an 80-character print width. For example, from `docs/`:

```sh
npx prettier --write AGENTS.md
npx prettier --check AGENTS.md
```

### Keybindings and actions

For Zed action shortcuts, use `docs_preprocessor` syntax without backticks:
`{#kb zed::OpenSettings}`. It renders the default macOS and Linux/Windows
bindings from the keymaps. Use `{#action zed::OpenSettings}` for a command
reference. Verify action names against existing docs or code; namespaces use
`snake_case` and actions use `PascalCase`.

Use backticks for literal keys or shortcuts that are not Zed action references,
such as another editor's shortcuts, modifier keys, or an explicit custom binding.
In prose, join simultaneous keys with `+` and sequences with spaces
(`Cmd+K Cmd+C`); identify macOS and Linux/Windows variants when they differ.
Preserve the actual keymap syntax inside JSON examples.

### Anchors and links

Use explicit `{#anchor-id}` headings for stable section links:

```markdown
## Getting Started {#getting-started}

### Custom Models {#anthropic-custom-models}
```

Anchor IDs are lowercase, hyphenated, descriptive, and unique within the page.
Verify incoming references before changing a URL or anchor.

Use relative links between docs, including anchors where useful:
`[Agent Panel](./agent-panel.md)`,
`[Custom Models](./llm-providers.md#anthropic-custom-models)`, or
`[Telemetry](../telemetry.md)` from a nested page. Link new sections to related
features, settings references, and guides.

### Code and settings

- Use inline code for setting names, paths, and commands: `format_on_save`,
  `.zed/settings.json`, `zed .`.
- Use language-labelled fenced blocks for configuration, file contents, and
  multi-line commands. Terminal commands use `sh`; inline commands can use
  backticks.
- Show complete, valid configuration with its surrounding structure. Add
  `[settings]` after the language for `settings.json`, or `[keymap]` for
  `keymap.json`.
- Show the Settings Editor approach first, then JSON as an alternative.
  Match model IDs and settings to current examples in `docs/src/`, rather than
  inventing or reusing retired values.

For example, "Or add this to your settings.json:" can introduce:

```json [settings]
{
  "agent": {
    "default_model": {
      "provider": "anthropic",
      "model": "claude-sonnet-4-5"
    }
  }
}
```

### Callouts, images, and tables

Use blockquotes with bold labels, reserving them for useful information:

```markdown
> **Note:** Important context.

> **Tip:** Practical advice that saves time.

> **Warn:** A potential issue or gotcha.
```

Use descriptive alt text for externally hosted images:

```markdown
![Alt text description](https://zed.dev/img/path/to/image.webp)
```

Use tables for settings mappings, shortcut comparisons, or feature comparisons
with clear columns.

## Content and voice

- Lead with what the reader can accomplish. Put the default experience and
  common tasks before configuration and edge cases.
- For how-to pages, give brief context, numbered steps, a working example, and
  relevant gotchas. For reference pages, define the feature, explain access or
  setup, then list options and examples.
- Organize providers or distinct features under descriptive headings with
  anchors, setup steps, and configuration examples. Add custom-model sections
  where applicable.
- Frame migration guides around tasks and existing muscle memory. Include
  shortcut mappings, missing capabilities, and explicit trade-offs without
  disparaging another editor.
- Write in second person and present tense. Keep sentences direct, practical,
  and concise. State limitations plainly and give workarounds when available.
- Let concrete behavior show value. Avoid unsupported superlatives, marketing
  language, "simply," "just," "easily," filler, excessive dashes, and
  announcements of honesty such as "to be frank."

Good: "To format on save, open the Settings Editor
({#kb zed::OpenSettings}), search for `format_on_save`, and set it to `on`."

Bad: "Zed provides a powerful and seamless formatting experience. Simply
navigate to settings to unlock incredible auto-formatting capabilities."

For more voice examples, see
[brand-writer](./.conventions/brand-writer/SKILL.md).

### Terminology

| Use             | Instead of                                                     |
| --------------- | -------------------------------------------------------------- |
| folder          | directory in user-facing prose                                 |
| project         | workspace when referring to the user's Zed project             |
| Settings Editor | settings UI, preferences                                       |
| command palette | command bar, action search                                     |
| language server | unexplained LSP (spell it out on first use)                    |
| panel           | tool window, sidebar; name the Project Panel or Terminal Panel |

Preserve exact identifiers, action namespaces, and UI labels even when they
contain different terminology. For rules-file precedence and platform-specific
settings/keymap paths, verify the relevant docs and implementation instead of
copying a cached list.

## Updating existing docs

- Update docs for new user-facing features or commands, changed defaults or
  keybindings, settings changes, removed functionality, and extension API changes.
  Internal refactors, tests, CI changes, and fixes restoring documented behavior
  generally do not need user documentation.
- Update existing sections rather than creating parallel explanations. Keep
  changes focused on the requested work and preserve documentation of existing
  functionality unless that functionality has changed.
- Document supported behavior, not speculative unreleased features or internal
  implementation details irrelevant to users. Verify settings and commands
  against the implementation and flag unresolved uncertainty for review.
- In summaries, explain the documentation impact and link relevant code changes,
  PRs, or issues when applicable.

## Pull request hygiene

Include `Release Notes:` as the final section in the PR body. For docs-only PRs:

```text
Release Notes:

- N/A
```
