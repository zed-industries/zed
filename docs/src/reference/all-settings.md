---
title: All Settings
description: "Complete reference for all Zed settings."
---

# All Settings

This is the complete reference for all Zed settings.

You may also want to change your [theme](../themes.md), configure your [key bindings](../key-bindings.md), set up [tasks](../tasks.md), or install [extensions](../extensions.md).

# Settings

The sections below document supported Zed settings.
Open the Settings Editor with {#action zed::OpenSettings} and search for a setting, or add the JSON configuration to your `settings.json`.
Defaults shown here are the top-level defaults; language, platform, and release-channel overrides can change them.

## Accessible Mode {#accessible-mode}

> **Warning:** Accessible mode is experimental and incomplete, and may not work as expected.

- Description: Optimize the interface for assistive technology, including keeping application menus expanded and individually reachable.
- Setting: `accessible_mode`
- Default: `false`

**Options**

`boolean` values

## Active Pane Modifiers

- Description: Styling settings applied to the active pane.
- Setting: `active_pane_modifiers`
- Default:

```json [settings]
{
  "active_pane_modifiers": {
    "border_size": 0.0,
    "inactive_opacity": 1.0
  }
}
```

### Border size

- Description: Size of the border surrounding the active pane. When set to 0, the active pane doesn't have any border. The border is drawn inset.
- Setting: `border_size`
- Default: `0.0`

**Options**

Non-negative `float` values

### Inactive Opacity

- Description: Opacity of inactive panels. When set to 1.0, inactive panes have the same opacity as the active pane. If set to 0, inactive pane content is not visible. Values are clamped to the [0.0, 1.0] range.
- Setting: `inactive_opacity`
- Default: `1.0`

**Options**

`float` values

## Zoomed Padding {#zoomed-padding}

- Description: Add padding around zoomed center panes and along the inner edge of zoomed dock panels.
- Setting: `zoomed_padding`
- Default: `true`

**Options**

`boolean` values

## Bottom Dock Layout

- Description: Control the layout of the bottom dock, relative to the left and right docks.
- Setting: `bottom_dock_layout`
- Default: `"contained"`

**Options**

1. Contain the bottom dock, giving the full height of the window to the left and right docks.

```json [settings]
{
  "bottom_dock_layout": "contained"
}
```

2. Give the bottom dock the full width of the window, truncating the left and right docks.

```json [settings]
{
  "bottom_dock_layout": "full"
}
```

3. Left align the bottom dock, truncating the left dock and giving the right dock the full height of the window.

```json [settings]
{
  "bottom_dock_layout": "left_aligned"
}
```

4. Right align the bottom dock, giving the left dock the full height of the window and truncating the right dock.

```json [settings]
{
  "bottom_dock_layout": "right_aligned"
}
```

## Agent Panel {#agent-panel}

To configure panel sizing, open the Settings Editor and search for “Agent Panel Default Width” or “Agent Panel Flexible Sizing”.

### Default Width {#agent-panel-default-width}

- Description: Default fixed width in pixels when the agent panel is docked to the left or right and `agent.flexible` is `false`.
- Setting: `agent.default_width`
- Default: `640`

### Flexible Sizing {#agent-panel-flexible-sizing}

- Description: Whether the agent panel uses flexible (proportional) sizing when docked to the left or right. When enabled, `agent.default_width` does not control the panel width, and double-clicking the panel's outer resize handle restores the default proportion.
- Setting: `agent.flexible`
- Default: `true`

**Options**

`boolean` values

To use a fixed reset width, disable flexible sizing in the Settings Editor. Or add this to your settings.json:

```json [settings]
{
  "agent": {
    "default_width": 640,
    "flexible": false
  }
}
```

See [Agent Panel visual customization](../visual-customization.md#agent-panel) for other panel appearance settings.

### Threads Sidebar Position {#agent-threads-sidebar-position}

- Description: Which side of the window displays the [Threads Sidebar](../ai/parallel-agents.md#threads-sidebar).
- Setting: `agent.threads_sidebar.position`
- Default: `"left"`

**Options**

`"left"` or `"right"`.

Open the Settings Editor and search for “Threads Sidebar Position”. Or add this to your `settings.json`:

```json [settings]
{
  "agent": {
    "threads_sidebar": {
      "position": "right"
    }
  }
}
```

### Threads Sidebar Default Width {#agent-threads-sidebar-default-width}

- Description: Default width in pixels of the [Threads Sidebar](../ai/parallel-agents.md#threads-sidebar).
- Setting: `agent.threads_sidebar.default_width`
- Default: `300`

**Options**

Numbers from `200` to `800` pixels (inclusive). Values outside this range are clamped to the nearest limit.

Open the Settings Editor and search for “Threads Sidebar Default Width”. Or add this to your `settings.json`:

```json [settings]
{
  "agent": {
    "threads_sidebar": {
      "default_width": 360
    }
  }
}
```

Changing this setting immediately updates the sidebar width, even if you previously resized it manually. You can also double-click the divider to reset the sidebar to the configured width.

Widths saved by older versions of Zed are preserved if they differ from the previous default of 300 pixels. A saved width of 300 pixels uses this setting instead.

### Threads Sidebar Auto Open {#agent-threads-sidebar-auto-open}

- Description: Whether opening a folder in an existing window automatically opens the [Threads Sidebar](../ai/parallel-agents.md#threads-sidebar).
- Setting: `agent.threads_sidebar.auto_open`
- Default: `true`

**Options**

`true` or `false`.

This applies when a folder opens in an existing window instead of a new one, which happens when `default_open_behavior` or `cli_default_open_behavior` is set to `existing_window`. With `false`, the folder still opens in that window, but the sidebar stays closed until you open it with {#action multi_workspace::ToggleWorkspaceSidebar}.

Open the Settings Editor and search for “Threads Sidebar Auto Open”. Or add this to your `settings.json`:

```json [settings]
{
  "agent": {
    "threads_sidebar": {
      "auto_open": false
    }
  }
}
```

## Agent UI Font Family {#agent-ui-font-family}

- Description: Font family for agent responses in the Agent Panel.
- Setting: `agent_ui_font_family`
- Default: `null` (inherits `ui_font_family`)

**Options**

A font family name, or leave unset to inherit the configured `ui_font_family`.

## Agent Buffer Font Family {#agent-buffer-font-family}

- Description: Font family for the Agent Panel's message editor, user messages, and code.
- Setting: `agent_buffer_font_family`
- Default: `null` (inherits `buffer_font_family`)

**Options**

A font family name, or leave unset to inherit the configured `buffer_font_family`.

## Agent Buffer Font Size {#agent-buffer-font-size}

- Description: Font size for the Agent Panel's message editor, user messages, and code, in pixels.
- Setting: `agent_buffer_font_size`
- Default: `12`

**Options**

Numbers from `6` to `100` pixels, inclusive.

## Agent UI Font Size

- Description: The font size for text in the agent panel. Inherits the UI font size if unset.
- Setting: `agent_ui_font_size`
- Default: `null`

**Options**

`integer` values from `6` to `100` pixels (inclusive)

## Allow Rewrap

- Description: Controls where the {#action editor::Rewrap} action is allowed in the current language scope
- Setting: `allow_rewrap`
- Default: `"in_comments"`

**Options**

1. Allow rewrap in comments only:

```json [settings]
{
  "allow_rewrap": "in_comments"
}
```

2. Allow rewrap in selections only:

```json [settings]
{
  "allow_rewrap": "in_selections"
}
```

3. Allow rewrap anywhere:

```json [settings]
{
  "allow_rewrap": "anywhere"
}
```

> Note: This setting has no effect in [Vim mode](../vim.md), as rewrap is already allowed everywhere.

## Auto Indent

- Description: Controls automatic indentation behavior when typing. This can be specified on a per-language basis.
- Setting: `auto_indent`
- Default: `syntax_aware`

**Options**

1. `syntax_aware`, adjusts indentation based on syntax context, using Tree-sitter to analyze the code structure:

```json [settings]
{
  "auto_indent": "syntax_aware"
}
```

2. `preserve_indent`, keeps the indentation of the current line when starting a new one, without adjusting for syntax:

```json [settings]
{
  "auto_indent": "preserve_indent"
}
```

3. `none`, disables automatic indentation, so new lines start at column 0:

```json [settings]
{
  "auto_indent": "none"
}
```

## Auto Indent On Paste

- Description: Whether indentation of pasted content should be adjusted based on the context
- Setting: `auto_indent_on_paste`
- Default: `true`

**Options**

`boolean` values

## Auto Install extensions

- Description: Define extensions to install automatically or never install.
- Setting: `auto_install_extensions`
- Default: `{ "html": true }`

**Options**

You can find the names of your currently installed extensions by listing the subfolders under the [extension installation location](../extensions/installing-extensions.md#installation-location):

On macOS:

```sh
ls ~/Library/Application\ Support/Zed/extensions/installed/
```

On Linux:

```sh
ls ~/.local/share/zed/extensions/installed
```

On Windows:

```pwsh
Get-ChildItem "$env:LOCALAPPDATA\Zed\extensions\installed" -Name
```

Define extensions which should be installed (`true`) or never installed (`false`).

```json [settings]
{
  "auto_install_extensions": {
    "html": true,
    "dockerfile": true,
    "docker-compose": false
  }
}
```

## Suggest Extensions

- Description: Whether to suggest installing extensions based on the files you open.
- Setting: `suggest_extensions`
- Default: `true`

**Options**

`boolean` values

```json [settings]
{
  "suggest_extensions": false
}
```

## Auto Update extensions

- Description: Disable auto-updates for specific extensions.
- Setting: `auto_update_extensions`
- Default: `{}`

**Options**

By default, every installed extension is auto-updated when Zed starts.
Add an extension here with `false` to pin it to its currently installed version.

```json [settings]
{
  "auto_update_extensions": {
    "html": false
  }
}
```

Selecting **Install Another Version…** from an extension's `⋯` menu on the Extensions
page ({#action zed::Extensions}) does this automatically.

## Granted Extension Capabilities {#granted-extension-capabilities}

- Description: Restrict what extensions are allowed to do: run processes, download files, and install npm packages.
- Setting: `granted_extension_capabilities`
- Default:

```json [settings]
{
  "granted_extension_capabilities": [
    { "kind": "process:exec", "command": "*", "args": ["**"] },
    { "kind": "download_file", "host": "*", "path": ["**"] },
    { "kind": "npm:install", "package": "*" }
  ]
}
```

By default, no limitations are applied to extensions.

> **Warning:** This setting is experimental and may change in a backward-incompatible way.
> Restrictions apply to all extensions at once. Expect an extension that needs a revoked capability to stop working.

Patterns are not globs: `*` matches exactly one whole value, such as a command, host, package, argument, or path segment, and `**` as the last element matches all remaining ones.
See [Restricting Capabilities](../extensions/capabilities.md#restricting-capabilities) for examples.

## Audio {#audio}

- Description: Select audio devices for calls.
- Setting: `audio`
- Default:

```json [settings]
{
  "audio": {
    "experimental.output_audio_device": null,
    "experimental.input_audio_device": null
  }
}
```

Select devices in the Settings Editor, which stores their device IDs in these fields.
Use `null` for the system default.
Unavailable devices fall back to the system default.
The dots are part of the literal property names, not nested objects.
See [Audio Settings](../collaboration/overview.md#audio-settings) for more information.

## Autosave

- Description: When to automatically save edited buffers.
- Setting: `autosave`
- Default: `off`

**Options**

1. To disable autosave, set it to `off`:

```json [settings]
{
  "autosave": "off"
}
```

2. To autosave when focus changes, use `on_focus_change`:

```json [settings]
{
  "autosave": "on_focus_change"
}
```

3. To autosave when the active window changes, use `on_window_change`:

```json [settings]
{
  "autosave": "on_window_change"
}
```

4. To autosave after an inactivity period, use `after_delay`:

```json [settings]
{
  "autosave": {
    "after_delay": {
      "milliseconds": 1000
    }
  }
}
```

Note that a save will be triggered when an unsaved tab is closed, even if this is earlier than the configured inactivity period.

## Autoscroll on Clicks

- Description: Whether to scroll when clicking near the edge of the visible text area.
- Setting: `autoscroll_on_clicks`
- Default: `false`

**Options**

`boolean` values

## Auto Signature Help

- Description: Show method signatures in the editor when inside parentheses.
- Setting: `auto_signature_help`
- Default: `false`

**Options**

`boolean` values

### Show Signature Help After Edits

- Description: Whether to show the signature help after completion or a bracket pair inserted. If `auto_signature_help` is enabled, this setting will be treated as enabled also.
- Setting: `show_signature_help_after_edits`
- Default: `false`

**Options**

`boolean` values

## Auto Update

- Description: Whether or not to automatically check for updates.
- Setting: `auto_update`
- Default: `true`

**Options**

`boolean` values

## Base Keymap

- Description: Base key bindings scheme. Base keymaps can be overridden with user keymaps.
- Setting: `base_keymap`
- Default: `Zed`

**Options**

1. Zed

```json [settings]
{
  "base_keymap": "Zed"
}
```

2. VS Code

```json [settings]
{
  "base_keymap": "VSCode"
}
```

3. Atom

```json [settings]
{
  "base_keymap": "Atom"
}
```

4. JetBrains

```json [settings]
{
  "base_keymap": "JetBrains"
}
```

5. Sublime Text

```json [settings]
{
  "base_keymap": "SublimeText"
}
```

6. TextMate

```json [settings]
{
  "base_keymap": "TextMate"
}
```

7. Emacs

```json [settings]
{
  "base_keymap": "Emacs"
}
```

8. Cursor

```json [settings]
{
  "base_keymap": "Cursor"
}
```

9. None

```json [settings]
{
  "base_keymap": "None"
}
```

## Buffer Font Family

- Description: The name of a font to use for rendering text in the editor.
- Setting: `buffer_font_family`
- Default: `.ZedMono`. This currently aliases to [Lilex](https://lilex.myrt.co).

**Options**

The name of any font family installed on the user's system, or `".ZedMono"`.

## Buffer Font Features

- Description: The OpenType features to enable for text in the editor.
- Setting: `buffer_font_features`
- Default: `null`
- Platform: macOS and Windows.

**Options**

Zed supports all OpenType features that can be enabled or disabled for a given buffer or terminal font, as well as setting values for font features.

For example, to disable font ligatures, add the following to your settings:

```json [settings]
{
  "buffer_font_features": {
    "calt": false
  }
}
```

You can also set other OpenType features, like setting `cv01` to `7`:

```json [settings]
{
  "buffer_font_features": {
    "cv01": 7
  }
}
```

## Buffer Font Fallbacks

- Description: Set the buffer text's font fallbacks, this will be merged with the platform's default fallbacks.
- Setting: `buffer_font_fallbacks`
- Default: `null`
- Platform: macOS and Windows.

**Options**

For example, to use `Nerd Font` as a fallback, add the following to your settings:

```json [settings]
{
  "buffer_font_fallbacks": ["Nerd Font"]
}
```

## Buffer Font Size

- Description: The default font size for text in the editor.
- Setting: `buffer_font_size`
- Default: `15`

**Options**

A font size from `6` to `100` pixels (inclusive)

## Buffer Font Weight

- Description: The default font weight for text in the editor.
- Setting: `buffer_font_weight`
- Default: `400`

**Options**

`integer` values between `100` and `900`

## Buffer Line Height

- Description: The default line height for text in the editor.
- Setting: `buffer_line_height`
- Default: `"comfortable"`

**Options**

`"standard"`, `"comfortable"` or `{ "custom": float }` (`1` is compact, `2` is loose)

## Centered Layout

- Description: Configuration for the centered layout mode.
- Setting: `centered_layout`
- Default:

```json [settings]
{
  "centered_layout": {
    "left_padding": 0.2,
    "right_padding": 0.2
  }
}
```

**Options**

The `left_padding` and `right_padding` options define the relative width of the
left and right padding of the central pane from the workspace when the centered layout mode is activated. Valid values range is from `0` to `0.4`.

## Close on File Delete

- Description: Whether to automatically close editor tabs when their corresponding files are deleted from disk.
- Setting: `close_on_file_delete`
- Default: `false`

**Options**

`boolean` values

When enabled, this setting will automatically close tabs for files that have been deleted from the file system. This is particularly useful for workflows involving temporary or scratch files that are frequently created and deleted. When disabled (default), deleted files remain open with a strikethrough through their tab title.

> Note: Dirty files (files with unsaved changes) will not be automatically closed even when this setting is enabled, ensuring you don't lose unsaved work.

## Close Panel on Toggle

- Description: Whether invoking a panel's `ToggleFocus` action while the panel is already focused closes the panel, instead of just moving focus back to the editor. This only applies to a panel's focus-toggle action, not to its regular visibility-toggle action.
- Setting: `close_panel_on_toggle`
- Default: `false`

**Options**

`boolean` values

## Code Lens

- Description: Whether and how to display code lenses from language servers. Code lenses show contextual information such as reference counts, implementations, and other metadata provided by the language server.
- Setting: `code_lens`
- Default: `off`

**Options**

1. `off`: Do not query and display code lenses.
2. `on`: Display code lenses from language servers above code elements.
3. `menu`: Display code lenses in the code action menu.

```json [settings]
{
  "code_lens": "on"
}
```

## Command Palette

### Use Command History

- Description: Whether to use command history ranking for sorting in the command palette.
- Setting: `command_palette.use_command_history`
- Default: `true`

Disabling this setting does not erase history.

```json [settings]
{
  "command_palette": {
    "use_command_history": false
  }
}
```

## Command Aliases {#command-aliases}

- Description: Map an exact command-palette query to a replacement query or action name.
- Setting: `command_aliases`
- Default: `{}`

For example:

```json [settings]
{
  "command_aliases": {
    "W": "workspace::Save"
  }
}
```

See [Command Mnemonics](../vim.md#command-mnemonics).

## Completion Menu {#completion-menu}

These top-level settings control the completion menu.

| Setting                       | Default   | Description                                                                               |
| ----------------------------- | --------- | ----------------------------------------------------------------------------------------- |
| `completion_menu_scrollbar`   | `"never"` | Scrollbar visibility: `"auto"`, `"system"`, `"always"`, or `"never"`.                     |
| `completion_detail_alignment` | `"left"`  | Alignment of completion details: `"left"` or `"right"`.                                   |
| `completion_menu_item_kind`   | `"off"`   | Use `"symbol"` to show syntax-colored single-letter kind badges, or `"off"` to hide them. |

See [Editor completion settings](../visual-customization.md#editor-lsp).

## Confirm Quit

- Description: Whether or not to prompt the user to confirm before closing the application.
- Setting: `confirm_quit`
- Default: `false`

**Options**

`boolean` values

## Copilot {#copilot}

- Description: Shared Copilot Chat and edit-prediction settings.
- Setting: `copilot`
- Default:

```json [settings]
{
  "copilot": {
    "enterprise_uri": null
  }
}
```

Set `enterprise_uri` to your enterprise instance URL.
Prediction-specific settings belong under `edit_predictions.copilot`.
See [Copilot Enterprise](../ai/use-an-existing-subscription.md#copilot-enterprise).

## Diagnostics Max Severity

- Description: Which level to use to filter out diagnostics displayed in the editor
- Setting: `diagnostics_max_severity`
- Default: `all`

**Options**

1. Allow all diagnostics (default):

```json [settings]
{
  "diagnostics_max_severity": "all"
}
```

2. Show only errors:

```json [settings]
{
  "diagnostics_max_severity": "error"
}
```

3. Show errors and warnings:

```json [settings]
{
  "diagnostics_max_severity": "warning"
}
```

4. Show errors, warnings, and information:

```json [settings]
{
  "diagnostics_max_severity": "info"
}
```

5. Show all including hints:

```json [settings]
{
  "diagnostics_max_severity": "hint"
}
```

## Diff View Style

- Description: How to display diffs in the editor.
- Setting: `diff_view_style`
- Default: `"split"`

**Options**

- `"unified"`: Show changes inline with added and deleted lines stacked vertically
- `"split"`: Display old and new versions side by side in separate panes (default)

See [Git documentation](../git.md#diff-view-styles) for more details.

## Minimum Split Diff Width {#minimum-split-diff-width}

- Description: Minimum editor width, in em-widths, for split diffs before switching to unified view.
- Setting: `minimum_split_diff_width`
- Default: `100`

**Options**

Non-negative numbers.
`0` disables the automatic fallback to unified view.
See [Diff View Styles](../git.md#diff-view-styles).

## Word Diff Enabled {#word-diff-enabled}

- Description: Highlight changed words within modified lines.
- Setting: `word_diff_enabled`
- Default: `true`

**Options**

`boolean` values

See [Word Diff Highlighting](../git.md#word-diff-highlighting).

## Disable AI

- Description: Whether to disable all AI features in Zed
- Setting: `disable_ai`
- Default: `false`

**Options**

`boolean` values

## Direnv Integration

- Description: Settings for [direnv](https://direnv.net/) integration. Requires `direnv` to be installed.
  `direnv` integration makes it possible to use the environment variables set by a `direnv` configuration to detect some language servers in `$PATH` instead of installing them.
  It also allows for those environment variables to be used in tasks.
- Setting: `load_direnv`
- Default: `"direct"`

**Options**

There are three options to choose from:

1. `shell_hook`: Use the shell hook to load direnv. This relies on direnv to activate upon entering the directory. Supports POSIX shells and fish.
2. `direct`: Use `direnv export json` to load direnv. This will load direnv directly without relying on the shell hook and might cause some inconsistencies. This allows direnv to work with any shell.
3. `disabled`: No shell environment will be loaded automatically; direnv must be invoked manually (e.g. with `direnv exec`) to be used.

## Double Click In Multibuffer

- Description: What to do when multibuffer is double clicked in some of its excerpts (parts of singleton buffers)
- Setting: `double_click_in_multibuffer`
- Default: `"select"`

**Options**

1. Behave as a regular buffer and select the whole word (default):

```json [settings]
{
  "double_click_in_multibuffer": "select"
}
```

2. Open the excerpt clicked as a new buffer in the new tab:

```json [settings]
{
  "double_click_in_multibuffer": "open"
}
```

For the case of "open", regular selection behavior can be achieved by holding `alt` when double clicking.

## Drop Target Size

- Description: Relative size of the drop target in the editor that will open dropped file as a split pane (0-0.5). For example, 0.25 means if you drop onto the top/bottom quarter of the pane a new vertical split will be used, if you drop onto the left/right quarter of the pane a new horizontal split will be used.
- Setting: `drop_target_size`
- Default: `0.2`

**Options**

`float` values between `0` and `0.5`

## Edit Predictions

- Description: Settings for edit predictions.
- Setting: `edit_predictions`
- Default:

```json [settings]
{
  "edit_predictions": {
    "disabled_globs": [
      "**/.env*",
      "**/*.pem",
      "**/*.key",
      "**/*.cert",
      "**/*.crt",
      "**/.dev.vars",
      "**/secrets.yml",
      "**/.zed/settings.json",
      "/**/zed/settings.json",
      "/**/zed/keymap.json"
    ]
  }
}
```

**Options**

### Edit Prediction Provider

- Description: Which edit prediction provider to use
- Setting: `provider`
- Default: `"zed"`

**Options**

1. Use Zeta as the edit prediction provider:

```json [settings]
{
  "edit_predictions": {
    "provider": "zed"
  }
}
```

2. Use Copilot as the edit prediction provider:

```json [settings]
{
  "edit_predictions": {
    "provider": "copilot"
  }
}
```

3. Turn off edit predictions across all providers

```json [settings]
{
  "edit_predictions": {
    "provider": "none"
  }
}
```

Other provider values are `"codestral"`, `"ollama"`, `"open_ai_compatible_api"`, and `"mercury"`.
See [Other Providers](../ai/edit-prediction.md#other-providers) for setup.

### Display and Data Collection {#edit-prediction-display-and-data-collection}

These settings belong inside the `edit_predictions` object.

| Setting                 | Default     | Description                                                                                         |
| ----------------------- | ----------- | --------------------------------------------------------------------------------------------------- |
| `mode`                  | `"eager"`   | Use `"eager"` for inline predictions, or `"subtle"` to preview with a modifier key where supported. |
| `allow_data_collection` | `"default"` | Training-data preference for Zed's edit predictions: `"default"`, `"yes"`, or `"no"`.               |

`"default"` uses the preference saved from the status bar, or disabled if none is saved.
`"yes"` opts in and `"no"` opts out, subject to account and organization policy.
Only open-source projects are eligible.
Other providers' data policies are not affected.
See [Switching Modes](../ai/edit-prediction.md#switching-modes) and [Edit Prediction Training Data](../ai/ai-improvement.md#edit-predictions).

### Copilot Predictions {#edit-predictions-copilot}

- Description: GitHub Copilot settings for edit predictions.
- Setting: `copilot`
- Default:

```json [settings]
{
  "edit_predictions": {
    "copilot": {
      "proxy": null,
      "proxy_no_verify": null,
      "enable_next_edit_suggestions": true
    }
  }
}
```

**Options**

- `proxy`: HTTP or HTTPS proxy URL for the Copilot language server.
- `proxy_no_verify`: Skip certificate verification for the proxy when `true`; not recommended.
- `enable_next_edit_suggestions`: Enable Copilot Next Edit Suggestions.

### Codestral Predictions {#edit-predictions-codestral}

- Description: Codestral settings for edit predictions.
- Setting: `codestral`
- Default:

```json [settings]
{
  "edit_predictions": {
    "codestral": {
      "api_url": "https://codestral.mistral.ai",
      "model": "codestral-latest",
      "max_tokens": 150
    }
  }
}
```

**Options**

- `api_url`: Codestral API URL.
- `model`: Model used for completions.
- `max_tokens`: Maximum generated tokens per completion.

### Ollama Predictions {#edit-predictions-ollama}

- Description: Ollama settings for edit predictions.
- Setting: `ollama`
- Default:

```json [settings]
{
  "edit_predictions": {
    "ollama": {
      "api_url": "http://localhost:11434",
      "model": "qwen2.5-coder:7b-base",
      "prompt_format": "infer",
      "max_output_tokens": 64
    }
  }
}
```

**Options**

- `api_url`: URL of your Ollama server.
- `model`: Ollama model used for predictions.
- `prompt_format`: Prompt format for the model; `"infer"` picks one from the model name.
- `max_output_tokens`: Maximum generated tokens.

### OpenAI-Compatible API Predictions {#edit-predictions-open-ai-compatible-api}

- Description: Settings for edit predictions from a self-hosted, OpenAI-compatible server.
- Setting: `open_ai_compatible_api`
- Default:

```json [settings]
{
  "edit_predictions": {
    "open_ai_compatible_api": {
      "api_url": "",
      "model": "",
      "prompt_format": "infer",
      "max_output_tokens": 64
    }
  }
}
```

**Options**

- `api_url`: Completion endpoint of your server; required.
- `model`: Model identifier sent to the server; required.
- `prompt_format`: Prompt format for the model; `"infer"` picks one from the model name.
- `max_output_tokens`: Maximum generated tokens.

The [Local and Self-Hosted Models](../ai/edit-prediction.md#local-and-self-hosted-models) guide lists the supported prompt formats and has complete Ollama and OpenAI-compatible examples.

### Disabled Globs

- Description: Disable edit predictions for files matching these glob patterns.
- Setting: `disabled_globs`
- Default: `["**/.env*", "**/*.pem", "**/*.key", "**/*.cert", "**/*.crt", "**/.dev.vars", "**/secrets.yml", "**/.zed/settings.json", "/**/zed/settings.json", "/**/zed/keymap.json"]`

**Options**

List of `string` values.

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "edit_predictions": {
    "disabled_globs": ["**/build/**", "..."]
  }
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

Set `[]` to clear the inherited list. Omit this setting to inherit it unchanged.

Relative patterns are matched against paths relative to the worktree root. Absolute patterns are matched against absolute paths. A leading `~` is expanded to your home folder.

### Prediction Debounce

- Description: How long Zed waits after you stop typing before automatically requesting an edit prediction.
- Setting: `edit_predictions.<provider>.prediction_debounce`
- Default: `75` for GitHub Copilot, `150` for Codestral, and `0` for Zed, Mercury, Ollama, and OpenAI-compatible APIs.

**Options**

Non-negative integer values representing milliseconds. Set this to `0` to disable the additional delay. Configure the value under the settings object for the selected provider:

```json [settings]
{
  "edit_predictions": {
    "provider": "open_ai_compatible_api",
    "open_ai_compatible_api": {
      "prediction_debounce": 500
    }
  }
}
```

See [Configuring the Prediction Debounce](../ai/edit-prediction.md#configuring-the-prediction-debounce) for more information.

### Edit Prediction Button

- Description: Whether to show the edit prediction button in the status bar. Hiding the button does not disable edit predictions.
- Setting: `edit_predictions.button`
- Default: `true`

**Options**

`boolean` values

## Edit Predictions Disabled in

- Setting: `edit_predictions_disabled_in`
- Description: Disable edit predictions in these language scopes, such as "comment" and "string".
- Default:

```json [settings]
{
  "edit_predictions_disabled_in": []
}
```

Use `"..."` to add scopes without repeating the inherited list. In project settings, it extends the user or parent configuration value. In language-specific settings, it extends the scopes inherited by that language. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "edit_predictions_disabled_in": ["comment"],
  "languages": {
    "Go": {
      "edit_predictions_disabled_in": ["string", "..."]
    }
  }
}
```

Inherited scopes are inserted at `"..."`, and duplicates keep their first occurrence.

Set `[]` to clear the inherited list. Omit this setting to inherit it unchanged.

## Current Line Highlight

- Description: How to highlight the current line in the editor.
- Setting: `current_line_highlight`
- Default: `all`

**Options**

1. Don't highlight the current line:

```json [settings]
{
  "current_line_highlight": "none"
}
```

2. Highlight the gutter area:

```json [settings]
{
  "current_line_highlight": "gutter"
}
```

3. Highlight the editor area:

```json [settings]
{
  "current_line_highlight": "line"
}
```

4. Highlight the full line:

```json [settings]
{
  "current_line_highlight": "all"
}
```

## Selection Highlight

- Description: Whether to highlight all occurrences of the selected text in an editor.
- Setting: `selection_highlight`
- Default: `true`

## Rounded Selection

- Description: Whether the text selection should have rounded corners.
- Setting: `rounded_selection`
- Default: `true`

## Minimum Contrast for Highlights {#minimum-contrast-for-highlights}

- Description: Minimum APCA perceptual contrast for editor text over highlight backgrounds.
- Setting: `minimum_contrast_for_highlights`
- Default: `45`

**Options**

Numbers from `0` to `106`, with `0` disabling contrast adjustment.

## Cursor Blink

- Description: Whether or not the cursor blinks.
- Setting: `cursor_blink`
- Default: `true`

**Options**

`boolean` values

## Cursor Shape

- Description: Cursor shape for the default editor.
- Setting: `cursor_shape`
- Default: `bar`

**Options**

1. A vertical bar:

```json [settings]
{
  "cursor_shape": "bar"
}
```

2. A block that surrounds the following character:

```json [settings]
{
  "cursor_shape": "block"
}
```

3. An underline / underscore that runs along the following character:

```json [settings]
{
  "cursor_shape": "underline"
}
```

4. A box drawn around the following character:

```json [settings]
{
  "cursor_shape": "hollow"
}
```

## Cursor Animation {#cursor-animation}

- Description: Animate movement of bar and block cursors, unless reduced motion is enabled.
- Setting: `cursor_animation`
- Default:

```json [settings]
{
  "cursor_animation": {
    "enabled": false
  }
}
```

## Gutter

- Description: Settings for the editor gutter
- Setting: `gutter`
- Default:

```json [settings]
{
  "gutter": {
    "line_numbers": true,
    "runnables": true,
    "bookmarks": true,
    "breakpoints": true,
    "folds": true,
    "min_line_number_digits": 4,
    "git_gutter_width": "default"
  }
}
```

**Options**

- `line_numbers`: Whether to show line numbers in the gutter
- `runnables`: Whether to show runnable buttons in the gutter
- `bookmarks`: Whether to show bookmarks in the gutter
- `breakpoints`: Whether to show breakpoints in the gutter
- `folds`: Whether to show fold buttons in the gutter
- `min_line_number_digits`: Minimum number of characters to reserve space for in the gutter
- `git_gutter_width`: The width, in pixels, of the git diff hunk indicators in the gutter. When `default`, the width scales with the buffer font size

## Hide Mouse

- Description: Determines when the mouse cursor should be hidden in response to keyboard input.
- Default: `on_typing_and_action`

**Options**

1. Never hide the mouse cursor:

```json [settings]
{
  "hide_mouse": "never"
}
```

2. Hide only when typing:

```json [settings]
{
  "hide_mouse": "on_typing"
}
```

3. Hide on typing and on key bindings that resolve to an action:

```json [settings]
{
  "hide_mouse": "on_typing_and_action"
}
```

## Reduce Motion

- Description: Whether to reduce non-essential motion in the UI, such as loading spinners and pulsating labels, by rendering them in a static state.
- Setting: `reduce_motion`
- Default: `off`

**Options**

1. Always reduce motion:

```json [settings]
{
  "reduce_motion": "on"
}
```

2. Never reduce motion:

```json [settings]
{
  "reduce_motion": "off"
}
```

## Snippet Sort Order

- Description: Determines how snippets are sorted relative to other completion items.
- Setting: `snippet_sort_order`
- Default: `inline`

**Options**

1. Place snippets at the top of the completion list:

```json [settings]
{
  "snippet_sort_order": "top"
}
```

2. Place snippets normally without any preference:

```json [settings]
{
  "snippet_sort_order": "inline"
}
```

3. Place snippets at the bottom of the completion list:

```json [settings]
{
  "snippet_sort_order": "bottom"
}
```

4. Do not show snippets in the completion list at all:

```json [settings]
{
  "snippet_sort_order": "none"
}
```

## Editor Scrollbar

- Description: Whether or not to show the editor scrollbar and various elements in it.
- Setting: `scrollbar`
- Default:

```json [settings]
{
  "scrollbar": {
    "show": "auto",
    "cursors": true,
    "git_diff": true,
    "search_results": true,
    "selected_text": true,
    "selected_symbol": true,
    "diagnostics": "all",
    "axes": {
      "horizontal": true,
      "vertical": true
    }
  }
}
```

### Show Mode

- Description: When to show the editor scrollbar.
- Setting: `show`
- Default: `auto`

**Options**

1. Show the scrollbar if there's important information or follow the system's configured behavior:

```json [settings]
{
  "scrollbar": {
    "show": "auto"
  }
}
```

2. Match the system's configured behavior:

```json [settings]
{
  "scrollbar": {
    "show": "system"
  }
}
```

3. Always show the scrollbar:

```json [settings]
{
  "scrollbar": {
    "show": "always"
  }
}
```

4. Never show the scrollbar:

```json [settings]
{
  "scrollbar": {
    "show": "never"
  }
}
```

### Cursor Indicators

- Description: Whether to show cursor positions in the scrollbar.
- Setting: `cursors`
- Default: `true`

Cursor indicators appear as small marks on the scrollbar showing where other collaborators' cursors are positioned in the file.

**Options**

`boolean` values

### Git Diff Indicators

- Description: Whether to show git diff indicators in the scrollbar.
- Setting: `git_diff`
- Default: `true`

Git diff indicators appear as colored marks showing lines that have been added, modified, or deleted compared to the git HEAD.

**Options**

`boolean` values

### Search Results Indicators

- Description: Whether to show buffer search results in the scrollbar.
- Setting: `search_results`
- Default: `true`

Search result indicators appear as marks showing all locations in the file where your current search query matches.

**Options**

`boolean` values

### Selected Text Indicators

- Description: Whether to show selected text occurrences in the scrollbar.
- Setting: `selected_text`
- Default: `true`

Selected text indicators appear as marks showing all occurrences of the currently selected text throughout the file.

**Options**

`boolean` values

### Selected Symbols Indicators

- Description: Whether to show selected symbol occurrences in the scrollbar.
- Setting: `selected_symbol`
- Default: `true`

Selected symbol indicators appear as marks showing all occurrences of the currently selected symbol (like a function or variable name) throughout the file.

**Options**

`boolean` values

### Diagnostics

- Description: Which diagnostic indicators to show in the scrollbar.
- Setting: `diagnostics`
- Default: `all`

Diagnostic indicators appear as colored marks showing errors, warnings, and other language server diagnostics at their corresponding line positions in the file.

**Options**

1. Show all diagnostics:

```json [settings]
{
  "scrollbar": {
    "diagnostics": "all"
  }
}
```

2. Do not show any diagnostics:

```json [settings]
{
  "scrollbar": {
    "diagnostics": "none"
  }
}
```

3. Show only errors:

```json [settings]
{
  "scrollbar": {
    "diagnostics": "error"
  }
}
```

4. Show only errors and warnings:

```json [settings]
{
  "scrollbar": {
    "diagnostics": "warning"
  }
}
```

5. Show only errors, warnings, and information:

```json [settings]
{
  "scrollbar": {
    "diagnostics": "information"
  }
}
```

### Axes

- Description: Forcefully enable or disable the scrollbar for each axis
- Setting: `axes`
- Default:

```json [settings]
{
  "scrollbar": {
    "axes": {
      "horizontal": true,
      "vertical": true
    }
  }
}
```

#### Horizontal

- Description: When false, forcefully disables the horizontal scrollbar. Otherwise, obey other settings.
- Setting: `horizontal`
- Default: `true`

**Options**

`boolean` values

#### Vertical

- Description: When false, forcefully disables the vertical scrollbar. Otherwise, obey other settings.
- Setting: `vertical`
- Default: `true`

**Options**

`boolean` values

## Minimap

- Description: Settings related to the editor's minimap, which provides an overview of your document.
- Setting: `minimap`
- Default:

```json [settings]
{
  "minimap": {
    "show": "never",
    "display_in": "active_editor",
    "max_width_columns": 80,
    "thumb": "always",
    "thumb_border": "left_open",
    "current_line_highlight": null
  }
}
```

### Show Mode

- Description: When to show the minimap in the editor.
- Setting: `show`
- Default: `never`

**Options**

1. Always show the minimap:

```json [settings]
{
  "minimap": {
    "show": "always"
  }
}
```

2. Show the minimap if the editor's scrollbars are visible:

```json [settings]
{
  "minimap": {
    "show": "auto"
  }
}
```

3. Never show the minimap:

```json [settings]
{
  "minimap": {
    "show": "never"
  }
}
```

### Display In {#minimap-display-in}

- Description: Which editors display the minimap when it is enabled.
- Setting: `display_in`
- Default: `"active_editor"`

**Options**

`"active_editor"` for the active editor in the active pane, or `"all_editors"` for all open editors.

### Maximum Width Columns {#minimap-max-width-columns}

- Description: Maximum number of columns to display in the minimap.
- Setting: `max_width_columns`
- Default: `80`

**Options**

Positive `integer` values

### Thumb Display

- Description: When to show the minimap thumb (the visible editor area) in the minimap.
- Setting: `thumb`
- Default: `always`

**Options**

1. Show the minimap thumb when hovering over the minimap:

```json [settings]
{
  "minimap": {
    "thumb": "hover"
  }
}
```

2. Always show the minimap thumb:

```json [settings]
{
  "minimap": {
    "thumb": "always"
  }
}
```

### Thumb Border

- Description: How the minimap thumb border should look.
- Setting: `thumb_border`
- Default: `left_open`

**Options**

1. Display a border on all sides of the thumb:

```json [settings]
{
  "minimap": {
    "thumb_border": "full"
  }
}
```

2. Display a border on all sides except the left side:

```json [settings]
{
  "minimap": {
    "thumb_border": "left_open"
  }
}
```

3. Display a border on all sides except the right side:

```json [settings]
{
  "minimap": {
    "thumb_border": "right_open"
  }
}
```

4. Display a border only on the left side:

```json [settings]
{
  "minimap": {
    "thumb_border": "left_only"
  }
}
```

5. Display the thumb without any border:

```json [settings]
{
  "minimap": {
    "thumb_border": "none"
  }
}
```

### Current Line Highlight

- Description: How to highlight the current line in the minimap.
- Setting: `current_line_highlight`
- Default: `null`

**Options**

1. Inherit the editor's current line highlight setting:

```json [settings]
{
  "minimap": {
    "current_line_highlight": null
  }
}
```

2. Highlight the current line in the minimap:

```json [settings]
{
  "minimap": {
    "current_line_highlight": "line"
  }
}
```

or

```json [settings]
{
  "minimap": {
    "current_line_highlight": "all"
  }
}
```

3. Do not highlight the current line in the minimap:

```json [settings]
{
  "minimap": {
    "current_line_highlight": "gutter"
  }
}
```

or

```json [settings]
{
  "minimap": {
    "current_line_highlight": "none"
  }
}
```

## Editor Tab Bar

- Description: Settings related to the editor's tab bar.
- Settings: `tab_bar`
- Default:

```json [settings]
{
  "tab_bar": {
    "show": true,
    "show_nav_history_buttons": true,
    "show_tab_bar_buttons": true,
    "show_pinned_tabs_in_separate_row": false
  }
}
```

### Show

- Description: Whether or not to show the tab bar in the editor.
- Setting: `show`
- Default: `true`

**Options**

`boolean` values

### Navigation History Buttons

- Description: Whether or not to show the navigation history buttons.
- Setting: `show_nav_history_buttons`
- Default: `true`

**Options**

`boolean` values

### Tab Bar Buttons

- Description: Whether or not to show the tab bar buttons.
- Setting: `show_tab_bar_buttons`
- Default: `true`

**Options**

`boolean` values

### Pinned Tabs in a Separate Row {#tab-bar-pinned-tabs}

- Description: Show pinned tabs in a top row and unpinned tabs in a bottom row, instead of keeping all tabs in one row.
- Setting: `show_pinned_tabs_in_separate_row`
- Default: `false`

**Options**

`boolean` values

## Tab Switcher {#tab-switcher}

- Description: Whether to preview files while cycling through the tab switcher.
- Setting: `tab_switcher`
- Default:

```json [settings]
{
  "tab_switcher": {
    "show_file_preview": true
  }
}
```

Set `show_file_preview` to `false` to wait until you confirm a selection before showing the file.
See [Tab Switcher](../tab-switcher.md).

## Editor Tabs

- Description: Configuration for the editor tabs.
- Setting: `tabs`
- Default:

```json [settings]
{
  "tabs": {
    "close_position": "right",
    "file_icons": false,
    "git_status": false,
    "activate_on_close": "history",
    "show_close_button": "hover",
    "show_diagnostics": "off"
  }
}
```

### Close Position

- Description: Where to display close button within a tab.
- Setting: `close_position`
- Default: `right`

**Options**

1. Display the close button on the right:

```json [settings]
{
  "tabs": {
    "close_position": "right"
  }
}
```

2. Display the close button on the left:

```json [settings]
{
  "tabs": {
    "close_position": "left"
  }
}
```

### File Icons

- Description: Whether to show the file icon for a tab.
- Setting: `file_icons`
- Default: `false`

### Git Status

- Description: Whether or not to show Git file status in tab.
- Setting: `git_status`
- Default: `false`

### Activate on close

- Description: What to do after closing the current tab.
- Setting: `activate_on_close`
- Default: `history`

**Options**

1.  Activate the tab that was open previously:

```json [settings]
{
  "tabs": {
    "activate_on_close": "history"
  }
}
```

2. Activate the right neighbour tab if present:

```json [settings]
{
  "tabs": {
    "activate_on_close": "neighbour"
  }
}
```

3. Activate the left neighbour tab if present:

```json [settings]
{
  "tabs": {
    "activate_on_close": "left_neighbour"
  }
}
```

### Show close button

- Description: Controls the appearance behavior of the tab's close button.
- Setting: `show_close_button`
- Default: `hover`

**Options**

1.  Show it just upon hovering the tab:

```json [settings]
{
  "tabs": {
    "show_close_button": "hover"
  }
}
```

2. Show it persistently:

```json [settings]
{
  "tabs": {
    "show_close_button": "always"
  }
}
```

3. Never show it, even if hovering it:

```json [settings]
{
  "tabs": {
    "show_close_button": "hidden"
  }
}
```

### Show Diagnostics

- Description: Whether to show diagnostics indicators in tabs. This setting only works when file icons are active and controls which files with diagnostic issues to mark.
- Setting: `show_diagnostics`
- Default: `off`

**Options**

1. Do not mark any files:

```json [settings]
{
  "tabs": {
    "show_diagnostics": "off"
  }
}
```

2. Only mark files with errors:

```json [settings]
{
  "tabs": {
    "show_diagnostics": "errors"
  }
}
```

3. Mark files with errors and warnings:

```json [settings]
{
  "tabs": {
    "show_diagnostics": "all"
  }
}
```

### Show Inline Code Actions

- Description: Whether to show code action button at start of buffer line.
- Setting: `inline_code_actions`
- Default: `true`

**Options**

`boolean` values

### Session

- Description: Controls Zed lifecycle-related behavior.
- Setting: `session`
- Default:

```json
{
  "session": {
    "restore_unsaved_buffers": true,
    "trust_all_worktrees": false
  }
}
```

**Options**

1.  Whether or not to restore unsaved buffers on restart:

```json [settings]
{
  "session": {
    "restore_unsaved_buffers": true
  }
}
```

If this is true, user won't be prompted whether to save/discard dirty files when closing the application.

2. Whether or not to skip worktree and workspace trust checks:

```json [settings]
{
  "session": {
    "trust_all_worktrees": false
  }
}
```

When trusted, project settings are synchronized automatically, language and MCP servers are downloaded and started automatically.

### Drag And Drop Selection

- Description: Whether to allow drag and drop text selection in buffer. `delay` is the milliseconds that must elapse before drag and drop is allowed. Otherwise, a new text selection is created.
- Setting: `drag_and_drop_selection`
- Default:

```json [settings]
{
  "drag_and_drop_selection": {
    "enabled": true,
    "delay": 300
  }
}
```

## Editor Toolbar

- Description: Whether or not to show various elements in the editor toolbar.
- Setting: `toolbar`
- Default:

```json [settings]
{
  "toolbar": {
    "breadcrumbs": true,
    "quick_actions": true,
    "selections_menu": true,
    "agent_review": true,
    "code_actions": false
  }
}
```

**Options**

Each option controls displaying of a particular toolbar element. If all elements are hidden, the editor toolbar is not displayed.

## Use System Tabs

- Description: Whether to allow windows to tab together based on the user's tabbing preference (macOS only).
- Setting: `use_system_window_tabs`
- Default: `false`

**Options**

This setting enables integration with macOS's native window tabbing feature. When set to `true`, Zed windows can be grouped together as tabs in a single macOS window, following the system-wide tabbing preferences set by the user (such as "Always", "In Full Screen", or "Never"). This setting is only available on macOS.

## Fullscreen Mode

- Description: Which fullscreen mode the `zed::ToggleFullScreen` action enters (macOS only).
- Setting: `fullscreen_mode`
- Default: `native`

**Options**

1. Use macOS's native fullscreen, which moves the window into its own Mission Control space:

```json
{
  "fullscreen_mode": "native"
}
```

2. Resize the window to cover the entire screen, including the menu bar and, on notched displays, the area around the notch:

```json
{
  "fullscreen_mode": "simple"
}
```

## Enable Language Server

- Description: Whether or not to use language servers to provide code intelligence.
- Setting: `enable_language_server`
- Default: `true`

**Options**

`boolean` values

## Ensure Final Newline On Save

- Description: Removes any lines containing only whitespace at the end of the file and ensures just one newline at the end.
- Setting: `ensure_final_newline_on_save`
- Default: `true`

**Options**

`boolean` values

## Line Ending

- Description: How line endings should be handled for new files and during format and save. This can be specified on a per-language basis.
- Setting: `line_ending`
- Default: `detect`

**Options**

1. To detect existing line endings and otherwise use the platform default (`lf` on Unix, `crlf` on Windows), set it to `detect`:

```json [settings]
{
  "line_ending": "detect"
}
```

2. To prefer LF (`\n`) for new files and files with no existing line ending, use `prefer_lf`:

```json [settings]
{
  "line_ending": "prefer_lf"
}
```

3. To prefer CRLF (`\r\n`) for new files and files with no existing line ending, use `prefer_crlf`:

```json [settings]
{
  "line_ending": "prefer_crlf"
}
```

4. To enforce LF (`\n`) during format and save, use `enforce_lf`:

```json [settings]
{
  "line_ending": "enforce_lf"
}
```

5. To enforce CRLF (`\r\n`) during format and save, use `enforce_crlf`:

```json [settings]
{
  "line_ending": "enforce_crlf"
}
```

The [`.editorconfig`](https://editorconfig.org) `end_of_line` property overrides this setting and behaves like `enforce_lf` or `enforce_crlf`.

## Expand Excerpt Lines

- Description: The default number of lines to expand excerpts in the multibuffer by
- Setting: `expand_excerpt_lines`
- Default: `5`

**Options**

Positive `integer` values

## Excerpt Context Lines

- Description: The number of lines of context to provide when showing excerpts in the multibuffer.
- Setting: `excerpt_context_lines`
- Default: `2`

**Options**

Positive `integer` value between 1 and 32. Values outside of this range will be clamped to this range.

## Extend Comment On Newline

- Description: Whether to start a new line with a comment when a previous line is a comment as well.
- Setting: `extend_comment_on_newline`
- Default: `true`

**Options**

`boolean` values

## Extend List on Newline {#extend-list-on-newline}

- Description: Continue a list when pressing Enter at the end of a list item, in languages that define list syntax.
- Setting: `extend_list_on_newline`
- Default: `true`

**Options**

`boolean` values

Markdown is the only built-in language that defines list syntax; extension languages can define their own.
Like other language settings, this can be set per language:

```json [settings]
{
  "languages": {
    "Markdown": {
      "extend_list_on_newline": false
    }
  }
}
```

The [Markdown List Continuation](../languages/markdown.md#list-continuation) section lists the supported list types.

## Indent List on Tab {#indent-list-on-tab}

- Description: Indent a list item when pressing Tab on a line that contains only a list marker, in languages that define list syntax.
- Setting: `indent_list_on_tab`
- Default: `true`

**Options**

`boolean` values

Like `extend_list_on_newline`, this can be set per language under `languages`.

## Status Bar

- Description: Control various elements in the status bar. Note that some items in the status bar have their own settings set elsewhere.
- Setting: `status_bar`
- Default:

```json [settings]
{
  "status_bar": {
    "show_active_file": false,
    "active_language_button": true,
    "cursor_position_button": true,
    "line_endings_button": false,
    "active_encoding_button": "non_utf8",
    "pending_keystrokes_indicator": true
  }
}
```

**Options**

- `show_active_file`: Whether to show the name of the active file in the status bar
- `active_language_button`: Whether to show the active language button (clicking it opens the language selector)
- `cursor_position_button`: Whether to show the cursor position button (clicking it opens the go-to-line/column input)
- `line_endings_button`: Whether to show the active line endings button (clicking it opens the line-ending selector)
- `active_encoding_button`: When to show the active encoding button: `"enabled"`, `"disabled"`, or `"non_utf8"` (only for encodings other than UTF-8 without BOM)
- `pending_keystrokes_indicator`: Whether to show an indicator while multi-stroke input is pending. If the input has a timeout, a countdown is shown and hovering the indicator pauses it. Its binding preview popover is disabled when the which-key popup is enabled (see [key bindings](../key-bindings.md#precedence))

There is an experimental setting that completely hides the status bar. This causes major usability problems (you will be unable to use many of Zed's features), but is provided for those who value screen real-estate above all else.

```json
"status_bar": {
  "experimental.show": false
}
```

## LSP

- Description: Configuration for language servers.
- Setting: `lsp`
- Default: `null`

**Options**

The following settings can be overridden for specific language servers:

- `initialization_options`
- `settings`

To override configuration for a language server, add an entry for that language server's name to the `lsp` value.

Some options are passed via `initialization_options` to the language server. These are for options which must be specified at language server startup and when changed will require restarting the language server.

For example to pass the `check` option to `rust-analyzer`, use the following configuration:

```json [settings]
{
  "lsp": {
    "rust-analyzer": {
      "initialization_options": {
        "check": {
          "command": "clippy" // rust-analyzer.check.command (default: "check")
        }
      }
    }
  }
}
```

While other options may be changed at a runtime and should be placed under `settings`:

```json [settings]
{
  "lsp": {
    "yaml-language-server": {
      "settings": {
        "yaml": {
          "keyOrdering": true // Enforces alphabetical ordering of keys in maps
        }
      }
    }
  }
}
```

## Global LSP Settings

- Description: Configuration for global LSP settings that apply to all language servers
- Setting: `global_lsp_settings`
- Default:

```json [settings]
{
  "global_lsp_settings": {
    "button": true,
    "request_timeout": 120,
    "max_buffer_line_length": 20000,
    "notifications": {
      // Timeout in milliseconds for automatically dismissing language server notifications.
      // Set to 0 to disable auto-dismiss.
      "dismiss_timeout_ms": 5000
    },
    "semantic_token_rules": []
  }
}
```

**Options**

- `button`: Whether to show the LSP status button in the status bar
- `request_timeout`: The maximum amount of time to wait for responses from language servers, in seconds. A value of `0` will result in no timeout being applied (causing all LSP responses to wait indefinitely until completed). Default: `120`
- `max_buffer_line_length`: The maximum line length a buffer may contain before Zed disables all language server features for that entire buffer. If any line exceeds this value, Zed does not open the buffer with language servers or send them buffer-specific requests. Default: `20000`
- `notifications`: Notification-related settings.
  - `dismiss_timeout_ms`: Timeout in milliseconds for automatically dismissing language server notifications. Set to 0 to disable auto-dismiss.

### Semantic Token Rules {#global-lsp-semantic-token-rules}

- Description: Customize semantic-token highlighting with rules that take precedence over the built-in rules.
- Setting: `semantic_token_rules`
- Default: `[]`

Each rule can match a `token_type` and a list of `token_modifiers` that must all be present.
Matching rules merge their styling properties, with earlier rules taking precedence for each property they supply.
Use `style` to list syntax-theme styles in preference order, and override them with `foreground_color`, `background_color`, `underline`, `strikethrough`, `font_weight`, or `font_style`.
Colors use hex strings; `underline` and `strikethrough` also accept booleans.
Font weights are `"normal"` or `"bold"`, and font styles are `"normal"` or `"italic"`.

```json [settings]
{
  "global_lsp_settings": {
    "semantic_token_rules": [
      {
        "token_type": "unresolvedReference",
        "foreground_color": "#c93f3f",
        "font_weight": "bold"
      }
    ]
  }
}
```

See [Semantic Tokens](#semantic-tokens) to enable semantic highlighting.

## LSP Results Location {#lsp-results-location}

- Description: Where to display language-server navigation results.
- Setting: `lsp_results_location`
- Default: `"multi_buffer"`

**Options**

- `"multi_buffer"`: Show results in a multibuffer.
- `"picker"`: Show results in a filterable picker.

An action's `open_results_in` argument overrides this setting.

## LSP Highlight Debounce

- Description: The debounce delay in milliseconds before querying highlights from the language server based on the current cursor location.
- Setting: `lsp_highlight_debounce`
- Default: `75`

**Options**

`integer` values representing milliseconds

## Focus Follows Mouse

- Description: Whether the focused panel follows the mouse location.
- Setting: `focus_follows_mouse`
- Default:

```json [settings]
{
  "focus_follows_mouse": {
    "enabled": false,
    "debounce_ms": 250
  }
}
```

### Enabled

- Description: Whether hovering over a dock or pane moves focus to it.
- Setting: `enabled`
- Default: `false`

**Options**

`boolean` values

### Debounce

- Description: How long the mouse must hover over a panel before it is focused, in milliseconds.
- Setting: `debounce_ms`
- Default: `250`

**Options**

Non-negative `integer` values

## Format On Save {#format-on-save}

- Description: Whether or not to perform a buffer format before saving.
- Setting: `format_on_save`
- Default: `off`

Zed ships `"format_on_save": "on"` as a per-language default for Astro, Dart, EEx, Elixir, Elm, Go, GraphQL, HEEx, Kotlin, Rust, Starlark, and Zig. Every other language uses the top-level default above. Use [`languages`](#languages) to configure individual languages differently.

**Options**

1. `on`, enables format on save obeying `formatter` setting:

```json [settings]
{
  "format_on_save": "on"
}
```

2. `off`, disables format on save:

```json [settings]
{
  "format_on_save": "off"
}
```

3. `modifications`, formats only lines with unstaged changes:

```json [settings]
{
  "format_on_save": "modifications"
}
```

This mode requires source control and LSP range formatting support. If no git diff is available or if the LSP doesn't support range formatting, formatting is skipped. This is useful for editing legacy codebases where you want to avoid formatting changes in unrelated code.

4. `modifications_if_available`, formats only modified lines with fallback to full file formatting:

```json [settings]
{
  "format_on_save": "modifications_if_available"
}
```

Similar to `modifications`, but behaves like `on` when range formatting cannot be applied: when no git diff is available (e.g., when source control is unavailable) or when the language server does not support range formatting. When a git diff is available but contains no unstaged changes, nothing is formatted.

## Formatter

- Description: How to perform a buffer format.
- Setting: `formatter`
- Default: `auto`

**Options**

1. To use the current language server, use `"language_server"`:

```json [settings]
{
  "formatter": "language_server"
}
```

2. Or to use an external command, use `"external"`. Specify the name of the formatting program to run, and an array of arguments to pass to the program. The buffer's text will be passed to the program on stdin, and the formatted output should be written to stdout. For example, the following command would strip trailing spaces using [`sed(1)`](https://linux.die.net/man/1/sed):

```json [settings]
{
  "formatter": {
    "external": {
      "command": "sed",
      "arguments": ["-e", "s/ *$//"]
    }
  }
}
```

Tools that rewrite files on disk instead of printing the formatted contents to stdout (such as `cargo fmt`) are not compatible with `"external"`: since Zed reads the formatted buffer from stdout, a formatter that emits nothing there will not update the buffer. For Rust, use `"formatter": "language_server"` or invoke `rustfmt` directly (which supports stdin/stdout via `--emit stdout`) instead of `cargo fmt`.

3. External formatters may optionally include a `{buffer_path}` placeholder which at runtime will include the path of the buffer being formatted. Formatters operate by receiving file content via standard input, reformatting it and then outputting it to standard output and so normally don't know the filename of what they are formatting. Tools like Prettier support receiving the file path via a command line argument which can then be used to impact formatting decisions.

> **Warning:** `{buffer_path}` should not be used to direct your formatter to read from a filename. Your formatter should only read from standard input and should not read or write files directly.

```json [settings]
  "formatter": {
    "external": {
      "command": "prettier",
      "arguments": ["--stdin-filepath", "{buffer_path}"]
    }
  }
```

4. Or to use code actions provided by the connected language servers, use `"code_actions"`:

```json [settings]
{
  "formatter": [
    // Use ESLint's --fix:
    { "code_action": "source.fixAll.eslint" },
    // Organize imports on save:
    { "code_action": "source.organizeImports" }
  ]
}
```

5. Or to use multiple formatters consecutively, use an array of formatters:

```json [settings]
{
  "formatter": [
    { "language_server": { "name": "rust-analyzer" } },
    {
      "external": {
        "command": "sed",
        "arguments": ["-e", "s/ *$//"]
      }
    }
  ]
}
```

Here `rust-analyzer` will be used first to format the code, followed by a call of sed.
If any of the formatters fails, the subsequent ones will still be executed.

6. To disable the formatter, use `"none"`. This setting disables the configured formatter, but any actions in `code_actions_on_format` will still be executed:

```json [settings]
{
  "formatter": "none"
}
```

## Code Actions on Format {#code-actions-on-format}

- Description: Language-server code actions to run before formatting, both manually and on save.
- Setting: `code_actions_on_format`
- Default: `{}`

Map code-action kinds to booleans:

```json [settings]
{
  "code_actions_on_format": {
    "source.organizeImports": true
  }
}
```

Go and Python enable import organization by default through their `languages` settings.
`format_on_save: "off"` suppresses these actions on save, but `formatter: "none"` does not disable them.

## Prettier {#prettier}

- Description: Configure Zed's built-in Prettier integration.
- Setting: `prettier`
- Default:

```json [settings]
{
  "prettier": {
    "allowed": false,
    "plugins": [],
    "parser": ""
  }
}
```

**Options**

- `allowed`: Whether automatic formatter selection can use Prettier.
- `plugins`: Prettier plugins to use.
- `parser`: Parser preference, or an empty string to leave it unspecified.

The default `languages` settings enable Prettier for languages such as JavaScript, TypeScript, CSS, JSON, and Markdown.
Other keys in this object are passed to Prettier as options when Zed uses its own Prettier installation rather than one installed in the project.
Unless set here, `tabWidth`, `printWidth`, and `useTabs` follow `tab_size`, `preferred_line_length`, and `hard_tabs`.

## Auto close

- Description: Whether to automatically add matching closing characters when typing opening parenthesis, bracket, brace, single or double quote characters.
- Setting: `use_autoclose`
- Default: `true`

**Options**

`boolean` values

## Always Treat Brackets As Autoclosed

- Description: Controls how the editor handles the autoclosed characters.
- Setting: `always_treat_brackets_as_autoclosed`
- Default: `false`

**Options**

`boolean` values

**Example**

If the setting is set to `true`:

1. Enter in the editor: `)))`
2. Move the cursor to the start: `^)))`
3. Enter again: `)))`

The result is still `)))` and not `))))))`, which is what it would be by default.

## File Scan Exclusions

- Setting: `file_scan_exclusions`
- Description: Exclude files matching these glob patterns from file scans, file searches, and the project file tree. Takes precedence over `file_scan_inclusions`.
- Default:

```json [settings]
{
  "file_scan_exclusions": [
    "**/.git",
    "**/.svn",
    "**/.hg",
    "**/.jj",
    "**/.sl",
    "**/.repo",
    "**/CVS",
    "**/.DS_Store",
    "**/Thumbs.db",
    "**/.classpath",
    "**/.settings"
  ]
}
```

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "file_scan_exclusions": ["**/node_modules", "..."]
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

## File Scan Inclusions

- Setting: `file_scan_inclusions`
- Description: Include files matching these glob patterns when scanning, even if ignored by Git. Note that broad patterns can slow file scanning. `file_scan_exclusions` takes precedence.
- Default:

```json [settings]
{
  "file_scan_inclusions": [".env*"]
}
```

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "file_scan_inclusions": ["**/build/**", "..."]
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

## File Search Exclusions

- Setting: `file_search_exclusions`
- Description: Exclude files and folders matching these glob patterns from project search and the agent's text search, including files inside matching folders. Unlike `file_scan_exclusions`, matching entries are still scanned and shown in the project panel. Enabling "Include Ignored" in project search, or `search.include_ignored`, also includes these entries.
- Default:

```json [settings]
{
  "file_search_exclusions": []
}
```

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "file_search_exclusions": ["**/vendor", "..."]
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

## File Finder Exclusions

- Setting: `file_finder_exclusions`
- Description: Exclude files and folders matching these glob patterns from the file finder, including files inside matching folders. Recently opened and currently open files are still suggested. Unlike `file_scan_exclusions`, matching entries are still scanned and shown in the project panel. Including ignored files in the file finder, or `file_finder.include_ignored`, also includes these entries.
- Default:

```json [settings]
{
  "file_finder_exclusions": []
}
```

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "file_finder_exclusions": ["**/vendor", "..."]
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

## File Scan Depth

- Setting: `file_scan_depth`
- Description: Maximum directory depth that Zed eagerly indexes outside of git repositories. Directories at this depth or deeper are indexed on demand: when expanded in the project panel or when a file inside them is opened. Contents of directories that were not indexed yet are invisible to the file finder and project search. When directories get deferred, the status bar of the affected window shows a brief "Partial file index" message. Set to `0` to always index everything eagerly and activate all git repositories immediately.
- Default: `5`

```json [settings]
{
  "file_scan_depth": 0
}
```

How the limit applies, case by case:

| Case                                                                    | Behavior                                                                                                    |
| ----------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Project rooted at a git repository, or at a subdirectory of one         | Indexed fully, the limit never applies                                                                      |
| Git repository rooted shallower than the limit (e.g. a repo under `~/`) | Its whole subtree is indexed fully, no matter how deep                                                      |
| Git repository rooted at or deeper than the limit                       | Not discovered eagerly; opening any file inside it registers it and indexes its whole subtree from then on  |
| Non-git tree shallower than the limit                                   | Indexed fully, nothing changes                                                                              |
| Non-git tree deeper than the limit (e.g. `~/`, `/`, large datasets)     | Indexed up to the limit, the rest on demand; unindexed contents are invisible to the file finder and search |
| Gitignored directories                                                  | Indexed on demand regardless of this setting, as always                                                     |
| `file_scan_inclusions` matches                                          | Always indexed, regardless of depth                                                                         |
| `file_scan_exclusions` matches                                          | Never indexed, regardless of depth                                                                          |

Directories loaded on demand stay indexed, but are deferred again after a restart or after a settings change triggers a worktree rescan.

`file_scan_depth` bounds where git repositories can be discovered; [repository activation](../git.md#repository-activation) decides what a discovered repository costs.
Note that any non-zero value defers git activation for repositories that are not directly inside a project root folder, no matter how large the value is; raising the limit indexes more directories eagerly but does not activate deeper repositories any earlier.
In multi-folder projects, depth is measured from each root folder separately.

## Scan Symbolic Links

- Description: When to scan content of linked directories.
- Setting: `scan_symlinks`
- Default: `expanded`

**Options**

1. Only scan symlinked directories when they've been expanded in the workspace (default):

```json [settings]
{
  "scan_symlinks": "expanded"
}
```

2. Always scan symlinked directories:

```json [settings]
{
  "scan_symlinks": "always"
}
```

When set to `expanded`, symbolic links are only scanned after you explicitly expand them in the project panel. When set to `always`, Zed follows all symbolic links and scans their contents when indexing the project, unless they match gitignore rules. The `always` option may have performance implications for projects with many or deeply nested symlinks.

## File Types

- Setting: `file_types`
- Description: Configure how Zed selects a language for a file based on its filename or extension. Supports glob entries.
- Default:

```json [settings]
{
  "file_types": {
    "JSONC": [
      "**/.zed/*.json",
      "**/.vscode/**/*.json",
      "**/{zed,Zed}/{settings,keymap,tasks,debug}.json",
      "tsconfig*.json"
    ],
    "Markdown": [".rules", ".cursorrules", ".windsurfrules", ".clinerules"],
    "Env": [".env.*"]
  }
}
```

**Examples**

To interpret all `.c` files as C++, files called `MyLockFile` as TOML and files starting with `Dockerfile` as Dockerfile:

```json [settings]
{
  "file_types": {
    "C++": ["c"],
    "TOML": ["MyLockFile"],
    "Dockerfile": ["Dockerfile*"]
  }
}
```

## Diagnostics

Configure `diagnostics` in your user `settings.json`. It isn't supported in a
project's `.zed/settings.json`.

- Description: Configuration for diagnostics-related features.
- Setting: `diagnostics`
- Default:

```json [settings]
{
  "diagnostics": {
    "button": true,
    "include_warnings": true,
    "lsp_pull_diagnostics": {
      "enabled": true,
      "debounce_ms": 50
    },
    "inline": {
      "enabled": false
    }
  }
}
```

**Options**

- `button`: Whether to show the project diagnostics button in the status bar
- `include_warnings`: Whether to show warnings or not by default

### LSP Pull Diagnostics {#lsp-pull-diagnostics}

- Description: Configure requests to language servers that support pull diagnostics.
- Setting: `lsp_pull_diagnostics`

| Setting       | Default | Description                                                                            |
| ------------- | ------- | -------------------------------------------------------------------------------------- |
| `enabled`     | `true`  | Whether to request pull diagnostics.                                                   |
| `debounce_ms` | `50`    | Minimum delay before requesting diagnostics, in milliseconds; `0` disables debouncing. |

### Inline Diagnostics

- Description: Whether or not to show diagnostics information inline.
- Setting: `inline`
- Default:

```json [settings]
{
  "diagnostics": {
    "inline": {
      "enabled": false,
      "update_debounce_ms": 150,
      "padding": 4,
      "min_column": 0,
      "max_severity": null
    }
  }
}
```

**Options**

1. Enable inline diagnostics.

```json [settings]
{
  "diagnostics": {
    "inline": {
      "enabled": true
    }
  }
}
```

2. Delay diagnostic updates until some time after the last diagnostic update.

```json [settings]
{
  "diagnostics": {
    "inline": {
      "enabled": true,
      "update_debounce_ms": 150
    }
  }
}
```

3. Set padding between the end of the source line and the start of the diagnostic.

```json [settings]
{
  "diagnostics": {
    "inline": {
      "enabled": true,
      "padding": 4
    }
  }
}
```

4. Horizontally align inline diagnostics at the given column.

```json [settings]
{
  "diagnostics": {
    "inline": {
      "enabled": true,
      "min_column": 80
    }
  }
}
```

5. Show only warning and error diagnostics.

```json [settings]
{
  "diagnostics": {
    "inline": {
      "enabled": true,
      "max_severity": "warning"
    }
  }
}
```

## Git

- Description: Configuration for git-related features.
- Setting: `git`
- Default:

```json [settings]
{
  "git": {
    "git_gutter": "tracked_files",
    "inline_blame": {
      "enabled": true
    },
    "branch_picker": {
      "show_author_name": true
    },
    "hunk_style": "staged_hollow"
  }
}
```

### Git Integration and Display {#git-integration-and-display}

These settings belong inside the `git` object.

| Setting                      | Default             | Description                                                            |
| ---------------------------- | ------------------- | ---------------------------------------------------------------------- |
| `disable_git`                | `false`             | Disable all Git integration, overriding the individual switches.       |
| `enable_status`              | `true`              | Enable Git status tracking.                                            |
| `enable_diff`                | `true`              | Enable Git diff display.                                               |
| `blame.show_avatar`          | `true`              | Show the commit author's avatar in blame information.                  |
| `file_diff.show_full_file`   | `true`              | Show the full file when opening a file diff, rather than changes only. |
| `path_style`                 | `"file_name_first"` | Use `"file_name_first"` or `"file_path_first"` in Git views.           |
| `show_stage_restore_buttons` | `true`              | Show stage and restore buttons on diff hunks.                          |

### Git Dates

In the Settings Editor, open **Version Control** to set **Date Format** and each
view's **Date Style**. The Git Panel's date style is under **Panels**.

`git.date_format` controls absolute dates across Git views:

- `"locale"` (default): keep each view's existing date format.
- `"iso"`: `YYYY-MM-DD HH:MM`.
- A [strftime format](https://man7.org/linux/man-pages/man3/strftime.3.html), such as
  `"%Y-%m-%d %H:%M:%S %z"`.

Dates use your local time zone. Empty or invalid formats fall back to `"locale"`.
Hovers, tooltips, and commit views always show absolute dates using this format.

Each view has its own `date_style`, either `"relative"` or `"absolute"`. The default
is `"relative"` for blame, inline blame (including the status bar), branch and stash
pickers, and Git Panel history. Git Graph rows default to `"absolute"`.

Or add this to your settings.json:

```json [settings]
{
  "git": {
    "date_format": "%Y-%m-%d %H:%M",
    "blame": { "date_style": "relative" },
    "inline_blame": { "date_style": "relative" },
    "branch_picker": { "date_style": "relative" },
    "stash_picker": { "date_style": "relative" }
  },
  "git_panel": { "date_style": "relative" },
  "git_graph": { "date_style": "absolute" }
}
```

### Git Gutter

- Description: Whether or not to show the git gutter.
- Setting: `git_gutter`
- Default: `tracked_files`

**Options**

1. Show git gutter in tracked files

```json [settings]
{
  "git": {
    "git_gutter": "tracked_files"
  }
}
```

2. Hide git gutter

```json [settings]
{
  "git": {
    "git_gutter": "hide"
  }
}
```

### Gutter Debounce

- Description: Sets the debounce threshold (in milliseconds) after which changes are reflected in the git gutter.
- Setting: `gutter_debounce`
- Default: `0`

**Options**

`integer` values representing milliseconds

Example:

```json [settings]
{
  "git": {
    "gutter_debounce": 100
  }
}
```

### Inline Git Blame

- Description: Whether or not to show git blame information inline, on the currently focused line.
- Setting: `inline_blame`
- Default:

```json [settings]
{
  "git": {
    "inline_blame": {
      "enabled": true,
      "location": "inline"
    }
  }
}
```

**Options**

1. Disable inline git blame:

```json [settings]
{
  "git": {
    "inline_blame": {
      "enabled": false
    }
  }
}
```

2. Only show inline git blame after a delay (that starts after cursor stops moving):

```json [settings]
{
  "git": {
    "inline_blame": {
      "delay_ms": 500
    }
  }
}
```

3. Show git blame in the status bar at the bottom of the window:

```json [settings]
{
  "git": {
    "inline_blame": {
      "location": "status_bar"
    }
  }
}
```

4. Show a commit summary next to the commit date and author:

```json [settings]
{
  "git": {
    "inline_blame": {
      "show_commit_summary": true
    }
  }
}
```

5. Use this as the minimum column at which to display inline blame information:

```json [settings]
{
  "git": {
    "inline_blame": {
      "min_column": 80
    }
  }
}
```

6. Set the padding between the end of the line and the inline blame hint, in ems:

```json [settings]
{
  "git": {
    "inline_blame": {
      "padding": 10
    }
  }
}
```

### Branch Picker

- Description: Configuration related to the branch picker.
- Setting: `branch_picker`
- Default:

```json [settings]
{
  "git": {
    "branch_picker": {
      "show_author_name": true
    }
  }
}
```

**Options**

1. Hide the author name in the branch picker:

```json [settings]
{
  "git": {
    "branch_picker": {
      "show_author_name": false
    }
  }
}
```

### Hunk Style

- Description: What styling we should use for the diff hunks.
- Setting: `hunk_style`
- Default:

```json [settings]
{
  "git": {
    "hunk_style": "staged_hollow"
  }
}
```

**Options**

1. Show the staged hunks faded out and with a border:

```json [settings]
{
  "git": {
    "hunk_style": "staged_hollow"
  }
}
```

2. Show unstaged hunks faded out and with a border:

```json [settings]
{
  "git": {
    "hunk_style": "unstaged_hollow"
  }
}
```

### Diff Base

- Description: Whether git features show changes relative to HEAD (uncommitted changes) or to the default branch (all changes on the current branch). Also available in the editor controls menu as "Diff Against Default Branch".
- Setting: `diff_base`
- Default:

```json [settings]
{
  "git": {
    "diff_base": "head"
  }
}
```

**Options**

1. Show working changes relative to HEAD:

```json [settings]
{
  "git": {
    "diff_base": "head"
  }
}
```

2. Show all branch changes relative to the merge base with the repository's default branch:

```json [settings]
{
  "git": {
    "diff_base": "default_branch"
  }
}
```

### Auto Fetch

- Description: Whether and how often to automatically fetch the default branch's remote and the current branch's upstream remote in the background. If the default branch is local, its upstream remote is used. If both refer to the same remote, it is fetched only once. Other remotes are not fetched. Auto-fetch never prompts for credentials, so it relies on credentials that can be supplied without interaction, such as an SSH agent or a credential helper answering from a keychain. It is also disabled for repositories in worktrees you have not trusted.
- Setting: `auto_fetch`
- Default:

```json [settings]
{
  "git": {
    "auto_fetch": {
      "enabled": false,
      "interval_secs": 60
    }
  }
}
```

**Options**

- `enabled`: Whether to automatically fetch in the background. Disabling it stops future fetches without interrupting a fetch already queued or running.
- `interval_secs`: How long to wait between automatic fetches, in seconds, starting after the previous fetch completes. Only applies when `enabled` is `true`. Values below 15 are clamped to 15.

In remote development, auto-fetch runs on the host that owns the checkout and
sends repository updates to your local Zed window. Your user settings are forwarded
to the SSH server; server settings override them. In a shared project, the host's
settings control auto-fetch for all collaborators. Configure `git.auto_fetch` in
user or server settings; Git settings are not read from project `.zed/settings.json`
files.

## Git Commit Buffer Font Size {#git-commit-buffer-font-size}

- Description: Font size for commit messages in the Git Panel and commit modal, in pixels.
- Setting: `git_commit_buffer_font_size`
- Default: `12`

**Options**

Numbers from `6` to `100` pixels, inclusive.

## Go to Definition Fallback

- Description: What to do when the {#action editor::GoToDefinition} action fails to find a definition
- Setting: `go_to_definition_fallback`
- Default: `"find_all_references"`

**Options**

1. Do nothing:

```json [settings]
{
  "go_to_definition_fallback": "none"
}
```

2. Find references for the same symbol (default):

```json [settings]
{
  "go_to_definition_fallback": "find_all_references"
}
```

## Go to Definition Scroll Strategy

- Description: How to scroll the target into view when navigating to a definition or reference (e.g. {#action editor::GoToDefinition}, {#action editor::GoToTypeDefinition}, {#action editor::FindAllReferences}).
- Setting: `go_to_definition_scroll_strategy`
- Default: `"center"`

**Options**

1. Vertically center the target in the viewport (default):

```json [settings]
{
  "go_to_definition_scroll_strategy": "center"
}
```

2. Scroll the minimum amount needed to make the target visible:

```json [settings]
{
  "go_to_definition_scroll_strategy": "minimum"
}
```

3. Scroll so the target appears near the top of the viewport:

```json [settings]
{
  "go_to_definition_scroll_strategy": "top"
}
```

4. Preserve the cursor's vertical position within the viewport, falling back to
   `center` when the cursor is offscreen.

```json [settings]
{
  "go_to_definition_scroll_strategy": "preserve"
}
```

## Hard Tabs

- Description: Whether to indent lines using tab characters or multiple spaces.
- Setting: `hard_tabs`
- Default: `false`

**Options**

`boolean` values

## Helix Mode

- Description: Whether or not to enable Helix mode. Enabling `helix_mode` also enables `vim_mode`. See the [Helix documentation](../helix.md) for more details.
- Setting: `helix_mode`
- Default: `false`

**Options**

`boolean` values

## Hidden Files {#hidden-files}

- Setting: `hidden_files`
- Description: Treat files and folders matching these glob patterns as hidden, including files inside matching folders. To [hide these entries](../project-panel.md#hiding-files), run `project panel: toggle hide hidden` from the command palette or set `project_panel.hide_hidden` to `true`.
- Default:

```json [settings]
{
  "hidden_files": ["**/.*"]
}
```

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "hidden_files": ["**/*.log", "..."],
  "project_panel": {
    "hide_hidden": true
  }
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

## Indent Guides

- Description: Configuration related to indent guides. Indent guides can be configured separately for each language.
- Setting: `indent_guides`
- Default:

```json [settings]
{
  "indent_guides": {
    "enabled": true,
    "line_width": 1,
    "active_line_width": 1,
    "coloring": "fixed",
    "background_coloring": "disabled"
  }
}
```

**Options**

1. Disable indent guides

```json [settings]
{
  "indent_guides": {
    "enabled": false
  }
}
```

2. Enable indent guides for a specific language.

```json [settings]
{
  "languages": {
    "Python": {
      "indent_guides": {
        "enabled": true
      }
    }
  }
}
```

3. Enable indent aware coloring ("rainbow indentation").
   The colors that are used for different indentation levels are defined in the theme (theme key: `accents`). They can be customized by using theme overrides.

```json [settings]
{
  "indent_guides": {
    "enabled": true,
    "coloring": "indent_aware"
  }
}
```

4. Enable indent aware background coloring ("rainbow indentation").
   The colors that are used for different indentation levels are defined in the theme (theme key: `accents`). They can be customized by using theme overrides.

```json [settings]
{
  "indent_guides": {
    "enabled": true,
    "coloring": "indent_aware",
    "background_coloring": "indent_aware"
  }
}
```

## Hover Popover Enabled

- Description: Whether or not to show the informational hover box when moving the mouse over symbols in the editor.
- Setting: `hover_popover_enabled`
- Default: `true`

**Options**

`boolean` values

## Hover Popover Delay

- Description: Time to wait in milliseconds before showing the informational hover box. This delay also applies to auto signature help when `auto_signature_help` is enabled.
- Setting: `hover_popover_delay`
- Default: `300`

**Options**

`integer` values representing milliseconds

## Hover Popover Sticky

- Description: Whether the hover popover sticks when the mouse moves toward it, allowing interaction with its contents before it disappears.
- Setting: `hover_popover_sticky`
- Default: `true`

**Options**

`boolean` values

## Hover Popover Hiding Delay

- Description: Time to wait in milliseconds before hiding the hover popover after the mouse moves away from the hover target. Only applies when `hover_popover_sticky` is enabled.
- Setting: `hover_popover_hiding_delay`
- Default: `300`

**Options**

`integer` values representing milliseconds

## Icon Theme

- Description: The icon theme setting can be specified in two forms - either as the name of an icon theme or as an object containing the `mode`, `dark`, and `light` icon themes for files/folders inside Zed.
- Setting: `icon_theme`
- Default: `Zed (Default)`

### Icon Theme Object

- Description: Specify the icon theme using an object that includes the `mode`, `dark`, and `light`.
- Setting: `icon_theme`
- Default:

```json [settings]
{
  "icon_theme": {
    "mode": "system",
    "dark": "Zed (Default)",
    "light": "Zed (Default)"
  }
}
```

### Mode

- Description: Specify the icon theme mode.
- Setting: `mode`
- Default: `system`

**Options**

1. Set the icon theme to dark mode

```json [settings]
{
  "icon_theme": {
    "mode": "dark",
    "dark": "Zed (Default)",
    "light": "Zed (Default)"
  }
}
```

2. Set the icon theme to light mode

```json [settings]
{
  "icon_theme": {
    "mode": "light",
    "dark": "Zed (Default)",
    "light": "Zed (Default)"
  }
}
```

3. Set the icon theme to system mode

```json [settings]
{
  "icon_theme": {
    "mode": "system",
    "dark": "Zed (Default)",
    "light": "Zed (Default)"
  }
}
```

### Dark

- Description: The name of the dark icon theme.
- Setting: `dark`
- Default: `Zed (Default)`

**Options**

Run the {#action icon_theme_selector::Toggle} action in the command palette to see a current list of valid icon theme names.

### Light

- Description: The name of the light icon theme.
- Setting: `light`
- Default: `Zed (Default)`

**Options**

Run the {#action icon_theme_selector::Toggle} action in the command palette to see a current list of valid icon theme names.

## Image Viewer

- Description: Settings for image viewer functionality
- Setting: `image_viewer`
- Default:

```json [settings]
{
  "image_viewer": {
    "unit": "binary"
  }
}
```

**Options**

### Unit

- Description: The unit for image file sizes
- Setting: `unit`
- Default: `"binary"`

**Options**

1. Use binary units (KiB, MiB):

```json [settings]
{
  "image_viewer": {
    "unit": "binary"
  }
}
```

2. Use decimal units (KB, MB):

```json [settings]
{
  "image_viewer": {
    "unit": "decimal"
  }
}
```

## Inlay hints

- Description: Configuration for displaying extra text with hints in the editor.
- Setting: `inlay_hints`
- Default:

```json [settings]
{
  "inlay_hints": {
    "enabled": false,
    "show_type_hints": true,
    "show_parameter_hints": true,
    "show_value_hints": true,
    "show_other_hints": true,
    "show_background": false,
    "edit_debounce_ms": 700,
    "scroll_debounce_ms": 50,
    "toggle_on_modifiers_press": null
  }
}
```

**Options**

`show_value_hints` toggles value hints.

Inlay hints querying consists of two parts: editor (client) and LSP server.
When the inlay settings above are changed to enable the hints, the editor will start to query certain types of hints and react on LSP hint refresh request from the server.
At this point, the server may or may not return hints depending on its implementation, further configuration might be needed, refer to the corresponding LSP server documentation.

The following languages have inlay hints preconfigured by Zed:

- [Go](../languages/go.md)
- [Rust](../languages/rust.md)
- [Svelte](../languages/svelte.md)
- [TypeScript](../languages/typescript.md)

Use the `lsp` section for the server configuration. Examples are provided in the corresponding language documentation.

Hints are not instantly queried in Zed, two kinds of debounces are used, either may be set to 0 to be disabled.
Settings-related hint updates are not debounced.

All possible config values for `toggle_on_modifiers_press` are:

```json [settings]
{
  "inlay_hints": {
    "toggle_on_modifiers_press": {
      "control": true,
      "shift": true,
      "alt": true,
      "platform": true,
      "function": true
    }
  }
}
```

Unspecified values have a `false` value, hints won't be toggled if all the modifiers are `false` or not all the modifiers are pressed.

## Journal

- Description: Configuration for the journal.
- Setting: `journal`
- Default:

```json [settings]
{
  "journal": {
    "path": "~",
    "hour_format": "hour12"
  }
}
```

### Path

- Description: The path of the directory where journal entries are stored. If an invalid path is specified, the journal will fall back to using `~` (the home directory).
- Setting: `path`
- Default: `~`

**Options**

`string` values

### Hour Format

- Description: The format to use for displaying hours in the journal.
- Setting: `hour_format`
- Default: `hour12`

**Options**

1. 12-hour format:

```json [settings]
{
  "journal": {
    "hour_format": "hour12"
  }
}
```

2. 24-hour format:

```json [settings]
{
  "journal": {
    "hour_format": "hour24"
  }
}
```

## JSX Tag Auto Close

- Description: Whether to automatically close JSX tags
- Setting: `jsx_tag_auto_close`
- Default:

```json [settings]
{
  "jsx_tag_auto_close": {
    "enabled": true
  }
}
```

**Options**

- `enabled`: Whether to enable automatic JSX tag closing

## Language Detection

- Description: Whether to automatically detect the language of an untitled buffer from its contents. Languages explicitly selected from the language selector are not changed.
- Setting: `language_detection`
- Default: `true`

**Options**

`boolean` values

## Languages

- Description: Configuration for specific languages.
- Setting: `languages`
- Default: `null`

**Options**

To override settings for a language, add an entry for that language's name to the `languages` value. Example:

```json [settings]
{
  "languages": {
    "C": {
      "format_on_save": "off",
      "preferred_line_length": 64,
      "soft_wrap": "bounded"
    },
    "JSON": {
      "tab_size": 4
    }
  }
}
```

The following settings can be overridden for each specific language:

- [`enable_language_server`](#enable-language-server)
- [`ensure_final_newline_on_save`](#ensure-final-newline-on-save)
- [`line_ending`](#line-ending)
- [`format_on_save`](#format-on-save)
- [`formatter`](#formatter)
- [`hard_tabs`](#hard-tabs)
- [`preferred_line_length`](#preferred-line-length)
- [`remove_trailing_whitespace_on_save`](#remove-trailing-whitespace-on-save)
- [`semantic_tokens`](#semantic-tokens)
- [`show_edit_predictions`](#show-edit-predictions)
- [`show_whitespaces`](#show-whitespaces)
- [`whitespace_map`](#whitespace-map)
- [`soft_wrap`](#soft-wrap)
- [`soft_wrap_indent`](#soft-wrap-indent)
- [`tab_size`](#tab-size)
- [`use_autoclose`](#auto-close)
- [`always_treat_brackets_as_autoclosed`](#always-treat-brackets-as-autoclosed)

These values take in the same options as the root-level settings with the same name.

### Document Symbols

- Description: Controls the source of document symbols used for outlines and breadcrumbs.
- Setting: `document_symbols`
- Default: `off`

**Options**

- `"off"`: Use tree-sitter queries to compute document symbols (default)
- `"on"`: Use the language server's `textDocument/documentSymbol` LSP response. When enabled, tree-sitter is not used for document symbols

LSP document symbols can provide more accurate symbols for complex language features (e.g., generic types, macros, decorators) that tree-sitter may not handle well. Use this when your language server provides better symbol information than the tree-sitter grammar.

Example:

```json [settings]
{
  "languages": {
    "TypeScript": {
      "document_symbols": "on"
    }
  }
}
```

## Language Servers {#language-servers}

- Description: Select and order language servers, usually within `languages.<Language>`.
- Setting: `language_servers`
- Default: `["..."]`

**Options**

An ordered list of server IDs.
Prefix a server ID with `!` to disable it, or use `"..."` to include the remaining eligible servers.
Opt-in servers must be named explicitly.
See [Choosing Language Servers](../configuring-languages.md#choosing-language-servers).

## Language Models

- Description: Configuration for language model providers
- Setting: `language_models`
- Default:

```json [settings]
{
  "language_models": {
    "anthropic": {
      "api_url": "https://api.anthropic.com"
    },
    "anthropic_compatible": {},
    "bedrock": {},
    "google": {
      "api_url": "https://generativelanguage.googleapis.com"
    },
    "ollama": {
      "api_url": "http://localhost:11434"
    },
    "llama.cpp": {
      "api_url": "http://localhost:8080"
    },
    "openai": {
      "api_url": "https://api.openai.com/v1"
    },
    "openai_compatible": {},
    "opencode": {
      "api_url": "https://opencode.ai/zen"
    },
    "open_router": {
      "api_url": "https://openrouter.ai/api/v1"
    },
    "lmstudio": {
      "api_url": "http://localhost:1234/api/v0"
    },
    "deepseek": {
      "api_url": "https://api.deepseek.com/v1"
    },
    "mistral": {
      "api_url": "https://api.mistral.ai/v1"
    },
    "vercel_ai_gateway": {
      "api_url": "https://ai-gateway.vercel.sh/v1"
    },
    "x_ai": {
      "api_url": "https://api.x.ai/v1"
    },
    "zed.dev": {}
  }
}
```

**Options**

Configuration for various AI model providers including API URLs and authentication settings.
See [LLM Providers](../ai/llm-providers.md#choose-a-model-access-path) for access methods, provider configuration, and custom model catalogs.
Edit-prediction providers are configured separately under `edit_predictions`.

## Line Indicator Format

- Description: Format for line indicator in the status bar
- Setting: `line_indicator_format`
- Default: `"long"`

**Options**

1. Short format:

```json [settings]
{
  "line_indicator_format": "short"
}
```

2. Long format:

```json [settings]
{
  "line_indicator_format": "long"
}
```

## Linked Edits

- Description: Whether to perform linked edits of associated ranges, if the language server supports it. For example, when editing opening `<html>` tag, the contents of the closing `</html>` tag will be edited as well.
- Setting: `linked_edits`
- Default: `true`

**Options**

`boolean` values

## LSP Document Colors

- Description: How to render LSP `textDocument/documentColor` colors in the editor
- Setting: `lsp_document_colors`
- Default: `inlay`

**Options**

1. `inlay`: Render document colors as inlay hints near the color text.
2. `background`: Draw a background behind the color text.
3. `border`: Draw a border around the color text.
4. `none`: Do not query and render document colors.

## LSP Document Links

- Description: Whether to query and display LSP `textDocument/documentLink` links in the editor
- Setting: `lsp_document_links`
- Default: `true`

**Options**

`boolean` values

## Log {#log}

- Description: Change how much Zed writes to its log for specific parts of the app.
- Setting: `log`
- Default: `{}`

Use this to get more detail while troubleshooting a feature, or to silence noisy messages in the Zed log ({#action zed::OpenLog}).
By default, Zed logs messages at `info` level and above.

**Options**

Keys are log scopes, usually crate names such as `client` or `project`.
Use a `::`-separated module path, such as `project::lsp_store`, for finer control.
Values are `"off"`, `"error"`, `"warn"`, `"info"`, `"debug"`, or `"trace"`.
Changes apply without restarting Zed.

```json [settings]
{
  "log": {
    "client": "warn",
    "project::lsp_store": "debug"
  }
}
```

## Markdown Preview {#markdown-preview}

- Description: Appearance and opening behavior of Markdown previews.
- Setting: `markdown_preview`
- Default:

```json [settings]
{
  "markdown_preview": {
    "font_size": null,
    "font_family": null,
    "code_font_family": null,
    "heading_font_weight": 600,
    "open_markdown_files_in_preview": false,
    "limit_content_width": true,
    "max_width": 800
  }
}
```

**Options**

- `font_size`: Font size in pixels, from `6` to `100`, or `null` to use the configured `ui_font_size`.
- `font_family`: Font family for preview text, or `null` to use `ui_font_family`.
- `code_font_family`: Font family for code blocks and inline code, or `null` to use `buffer_font_family`.
- `heading_font_weight`: Font weight for headings in CSS units, from `100` to `900`.
- `open_markdown_files_in_preview`: Whether to open Markdown files in the rendered preview automatically.
- `limit_content_width`: Whether to constrain and center preview content using `max_width`.
- `max_width`: Maximum content width in pixels when `limit_content_width` is enabled.

## Mermaid Font Family {#mermaid-font-family}

- Description: Font family for text in Mermaid diagrams rendered in the Agent Panel and Markdown preview.
- Setting: `mermaid_font_family`
- Default: `null` (inherits `ui_font_family`)

**Options**

A font family name, or leave unset to inherit the configured `ui_font_family`.

## Max Tabs

- Description: Maximum number of tabs to show in the tab bar
- Setting: `max_tabs`
- Default: `null`

**Options**

Positive `integer` values or `null` for unlimited tabs

## Middle Click Paste (Linux only)

- Description: Enable middle-click paste on Linux
- Setting: `middle_click_paste`
- Default: `true`

**Options**

`boolean` values

## Modeline Lines

- Description: Number of lines to search for [modelines](../modelines.md) at the beginning and end of files
- Setting: `modeline_lines`
- Default: `5`

**Options**

Positive `integer` values, or `0` to disable modeline parsing

## Multi Cursor Modifier

- Description: Determines the modifier to be used to add multiple cursors with the mouse. The open hover link mouse gestures will adapt such that it does not conflict with the multicursor modifier.
- Setting: `multi_cursor_modifier`
- Default: `alt`

**Options**

1. Maps to `Alt` on Linux and Windows and to `Option` on macOS:

```json [settings]
{
  "multi_cursor_modifier": "alt"
}
```

2. Maps to `Control` on Linux and Windows and to `Command` on macOS:

```json [settings]
{
  "multi_cursor_modifier": "cmd_or_ctrl" // alias: "cmd", "ctrl"
}
```

## Node

- Description: Configuration for Node.js integration
- Setting: `node`
- Default:

```json [settings]
{
  "node": {
    "ignore_system_version": false,
    "path": null,
    "npm_path": null
  }
}
```

**Options**

- `ignore_system_version`: Whether to ignore the system Node.js version
- `path`: Custom path to Node.js binary
- `npm_path`: Custom path to npm binary

## Network Proxy

- Description: Configure a network proxy for Zed.
- Setting: `proxy`
- Default: `null`

**Options**

The proxy setting must contain a URL to the proxy.

The following URI schemes are supported:

- `http`
- `https`
- `socks4` - SOCKS4 proxy with local DNS
- `socks4a` - SOCKS4 proxy with remote DNS
- `socks5` - SOCKS5 proxy with local DNS
- `socks5h` - SOCKS5 proxy with remote DNS

`http` will be used when no scheme is specified.

By default no proxy will be used, or Zed will attempt to retrieve proxy settings from environment variables, such as `http_proxy`, `HTTP_PROXY`, `https_proxy`, `HTTPS_PROXY`, `all_proxy`, `ALL_PROXY`, `no_proxy` and `NO_PROXY`.

For example, to set an `http` proxy, add the following to your settings:

```json [settings]
{
  "proxy": "http://127.0.0.1:10809"
}
```

Or to set a `socks5` proxy:

```json [settings]
{
  "proxy": "socks5h://localhost:10808"
}
```

If you wish to exclude certain hosts from using the proxy, set the `NO_PROXY` environment variable. This accepts a comma-separated list of hostnames, host suffixes, IPv4/IPv6 addresses or blocks that should not use the proxy. For example if your environment included `NO_PROXY="google.com, 192.168.1.0/24"` all hosts in `192.168.1.*`, `google.com` and `*.google.com` would bypass the proxy. See [reqwest NoProxy docs](https://docs.rs/reqwest/latest/reqwest/struct.NoProxy.html#method.from_string) for more.

## Server URL {#server-url}

- Description: URL of the Zed service.
- Setting: `server_url`
- Default: `"https://zed.dev"`

The `ZED_SERVER_URL` environment variable takes precedence over this setting.

## Default Open Behavior {#default-open-behavior}

- Description: Default behavior when opening projects through the UI or external open requests.
- Setting: `default_open_behavior`
- Default: `"existing_window"`

**Options**

- `"existing_window"`: Open projects in the current window.
- `"new_window"`: Prefer a new window.

External requests can still reuse an existing project for matching subpaths.
See [Windows & Projects](../windows-and-projects.md#via-settings).

## CLI Default Open Behavior {#cli-default-open-behavior}

- Description: Default behavior when opening paths from the CLI without an explicit opening flag.
- Setting: `cli_default_open_behavior`
- Default: `"existing_window"`

**Options**

- `"existing_window"`: Open projects in the current window.
- `"new_window"`: Prefer a new window, but reuse an existing project for matching subpaths.

See [CLI Reference](./cli.md).

## On Last Window Closed

- Description: What to do when the last window is closed
- Setting: `on_last_window_closed`
- Default: `"platform_default"`

**Options**

1. Use platform default behavior:

```json [settings]
{
  "on_last_window_closed": "platform_default"
}
```

2. Always quit the application:

```json [settings]
{
  "on_last_window_closed": "quit_app"
}
```

## On New Window

- Description: What to show when opening a new window.
- Setting: `on_new_window`
- Default: `"launchpad"`

In the Settings Editor, search for `On New Window` and choose an option.

**Options**

1. Show an empty untitled buffer:

```json [settings]
{
  "on_new_window": "empty_tab"
}
```

2. Show the launchpad with recent projects:

```json [settings]
{
  "on_new_window": "launchpad"
}
```

3. Open a README when a new or reopened project has no open items:

In the Settings Editor, set `On New Window` to `Readme`.

Or add this to your settings.json:

```json [settings]
{
  "on_new_window": "readme"
}
```

Zed opens one README from the first project root with a match.
Zed checks `README.md`, `readme.md`, `Readme.md`, `README`, `readme`, `Readme`, `README.txt`, `readme.txt`, and `Readme.txt`, in that order.
These are direct root-level file checks, not a directory scan.
Other spellings do not match, even on case-insensitive filesystems.
File-index exclusions do not affect README discovery.
Adding a folder to an already open project does not open a README.
Files passed when opening the project and restored tabs take precedence.
The README opens in a temporary [preview tab](#preview-tabs) when `preview_tabs.enabled` is `true`, or a regular tab otherwise.
Zed uses your existing file opener settings, without forcing a rendered Markdown preview.
If no matching README exists, Zed leaves the project's pane empty.

## Instrumentation

- Description: Configuration for developer-oriented instrumentation tools (profilers, tracers, etc.) that can be toggled at runtime.
- Setting: `instrumentation`
- Default:

```json
{
  "instrumentation": {
    "performance_profiler": {
      "enabled": false
    }
  }
}
```

### Performance Profiler

- Description: Collects timing data for foreground and background executor tasks so they can be inspected via the {#action zed::OpenPerformanceProfiler} action. Enabling this may lead to increased memory usage, hence it's disabled by default for regular builds.
- Setting: `instrumentation.performance_profiler.enabled`
- Default: `false`

**Options**

`boolean` values

## Profiles

- Description: Configuration profiles that can be temporarily applied on top of existing settings or Zed's defaults.
- Setting: `profiles`
- Default: `{}`

**Options**

Each profile is an object with the following optional fields:

- `base`: What settings to start from before applying the profile's overrides.
  - `"user"` (default): Apply on top of your current user settings.
  - `"default"`: Apply on top of Zed's default settings, ignoring user customizations.
- `settings`: The settings overrides for this profile.

Examples:

```json [settings]
{
  "profiles": {
    "Presentation": {
      "settings": {
        "buffer_font_size": 20,
        "ui_font_size": 18,
        "theme": "One Light"
      }
    },
    "Clean Slate": {
      "base": "default",
      "settings": {
        "theme": "Ayu Dark"
      }
    }
  }
}
```

## Preview tabs

- Description:
  Preview tabs allow you to open files in preview mode. A pane keeps at most one preview tab at a time, so opening another file in preview mode takes over that slot. Switching to a file that is already open does not close the preview tab. This is useful for quickly viewing files without cluttering your workspace. Preview tabs display their file names in italics. \
  There are several ways to convert a preview tab into a regular tab:

  - Double-clicking on the file
  - Double-clicking on the tab header
  - Using the {#action project_panel::OpenPermanent} action
  - Editing the file
  - Dragging the file to a different pane
  - Pinning the tab with the {#action pane::TogglePinTab} action
  - Using the {#action pane::TogglePreviewTab} action

- Setting: `preview_tabs`
- Default:

```json [settings]
{
  "preview_tabs": {
    "enabled": true,
    "enable_preview_from_project_panel": true,
    "enable_preview_from_file_finder": false,
    "enable_preview_from_multibuffer": true,
    "enable_preview_multibuffer_from_code_navigation": false,
    "enable_preview_file_from_code_navigation": true,
    "enable_keep_preview_on_code_navigation": false
  }
}
```

### Enable preview from project panel

- Description: Determines whether to open files in preview mode when opened from the project panel with a single click or the {#action project_panel::Open} action ({#kb project_panel::Open}).
- Setting: `enable_preview_from_project_panel`
- Default: `true`

**Options**

`boolean` values

### Enable preview from file finder

- Description: Determines whether to open files in preview mode when selected from the file finder.
- Setting: `enable_preview_from_file_finder`
- Default: `false`

**Options**

`boolean` values

### Enable preview from multibuffer

- Description: Determines whether to open files in preview mode when opened from a multibuffer.
- Setting: `enable_preview_from_multibuffer`
- Default: `true`

**Options**

`boolean` values

### Enable preview multibuffer from code navigation

- Description: Determines whether to open tabs in preview mode when code navigation is used to open a multibuffer.
- Setting: `enable_preview_multibuffer_from_code_navigation`
- Default: `false`

**Options**

`boolean` values

### Enable preview file from code navigation

- Description: Determines whether to open tabs in preview mode when code navigation is used to open a single file.
- Setting: `enable_preview_file_from_code_navigation`
- Default: `true`

**Options**

`boolean` values

### Enable keep preview on code navigation

- Description: Determines whether to keep tabs in preview mode when code navigation is used to navigate away from them. If `enable_preview_file_from_code_navigation` or `enable_preview_multibuffer_from_code_navigation` is also true, the new tab may replace the existing one.
- Setting: `enable_keep_preview_on_code_navigation`
- Default: `false`

**Options**

`boolean` values

## Call Hierarchy

These settings belong inside the `call_hierarchy` object.

### Modal Max Width

- Description: Max-width of the call hierarchy modal. It can take one of these values: `small`, `medium`, `large`, `xlarge`, and `full`.
- Setting: `modal_max_width`
- Default: `medium`

## File Finder

These settings belong inside the `file_finder` object.

### File Icons

- Description: Whether to show file icons in the file finder.
- Setting: `file_icons`
- Default: `true`

### Modal Max Width

- Description: Max-width of the file finder modal. It can take one of these values: `small`, `medium`, `large`, `xlarge`, and `full`.
- Setting: `modal_max_width`
- Default: `small`

### Skip Focus For Active In Search

- Description: Determines whether the file finder should skip focus for the active file in search results.
- Setting: `skip_focus_for_active_in_search`
- Default: `true`

### Include Ignored {#file-finder-include-ignored}

- Description: Which ignored files to include in file finder results.
- Setting: `include_ignored`
- Default: `"smart"`

**Options**

- `"all"`: Include indexed ignored files.
- `"indexed"`: Exclude ignored files unless explicitly included, such as through `file_scan_inclusions`.
- `"smart"`: Include ignored files for each searched worktree whose root is itself ignored.

### Include Channels {#file-finder-include-channels}

- Description: Include text channels in file finder results.
- Setting: `include_channels`
- Default: `false`

**Options**

`boolean` values

### Prefill Query from Selection {#file-finder-prefill-query-from-selection}

- Description: Prefill the file finder query with text selected in the focused item, such as an editor or terminal.
- Setting: `prefill_query_from_selection`
- Default: `false`

**Options**

`boolean` values

## Pane Split Direction Horizontal

- Description: The direction that you want to split panes horizontally
- Setting: `pane_split_direction_horizontal`
- Default: `"down"`

**Options**

1. Split upward:

```json [settings]
{
  "pane_split_direction_horizontal": "up"
}
```

2. Split downward:

```json [settings]
{
  "pane_split_direction_horizontal": "down"
}
```

## Pane Split Direction Vertical

- Description: The direction that you want to split panes vertically
- Setting: `pane_split_direction_vertical`
- Default: `"right"`

**Options**

1. Split to the left:

```json [settings]
{
  "pane_split_direction_vertical": "left"
}
```

2. Split to the right:

```json [settings]
{
  "pane_split_direction_vertical": "right"
}
```

## Preferred Line Length

- Description: The column at which to soft-wrap lines, for buffers where soft-wrap is enabled. The {#action editor::Rewrap} action also wraps to this column by default, whether or not soft-wrap is enabled.
- Setting: `preferred_line_length`
- Default: `80`

**Options**

`integer` values

## Private Files

- Description: Globs to match against file paths to determine if a file is private
- Setting: `private_files`
- Default: `["**/.env*", "**/*.pem", "**/*.key", "**/*.cert", "**/*.crt", "**/secrets.yml"]`

**Options**

List of `string` glob patterns

## Read-Only Files {#read-only-files}

- Setting: `read_only_files`
- Description: Treat files matching these glob patterns as read-only when opened. You can view but not edit them, which is useful for build outputs, external dependencies, or generated files.
- Default:

```json [settings]
{
  "read_only_files": []
}
```

Use `"..."` to add patterns without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list.

```json [settings]
{
  "read_only_files": ["**/build/**", "..."]
}
```

Inherited patterns are inserted at `"..."`, and duplicates keep their first occurrence.

## SSH Connections {#ssh-connections}

- Description: SSH servers and their projects shown in the Remote Projects dialog ({#kb projects::OpenRemote}).
- Setting: `ssh_connections`
- Default: `[]`

Zed adds an entry when you connect to a new server from that dialog, and you can edit the entries directly:

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "username": "me",
      "nickname": "dev-box",
      "projects": [{ "paths": ["~/code/zed/zed"] }]
    }
  ]
}
```

Each entry requires `host`.
Optional fields include `username`, `port`, `args`, `nickname`, `projects`, `upload_binary_over_ssh`, `port_forwards`, and `connection_timeout` in seconds, all described in [Remote Development Configuration](../remote-development.md#configuration).

## Read SSH Config

- Description: Whether to read SSH configuration files
- Setting: `read_ssh_config`
- Default: `true`

**Options**

`boolean` values

## Redact Private Values

- Description: Hide the values of variables from visual display in private files
- Setting: `redact_private_values`
- Default: `false`

**Options**

`boolean` values

## Relative Line Numbers

- Description: Whether to show relative line numbers in the gutter
- Setting: `relative_line_numbers`
- Default: `"disabled"`

**Options**

1. Show relative line numbers in the gutter whilst counting wrapped lines as one line:

```json [settings]
{
  "relative_line_numbers": "enabled"
}
```

2. Show relative line numbers in the gutter, including wrapped lines in the counting:

```json [settings]
{
  "relative_line_numbers": "wrapped"
}
```

2. Do not use relative line numbers:

```json [settings]
{
  "relative_line_numbers": "disabled"
}
```

## Remove Trailing Whitespace On Save

- Description: Whether or not to remove any trailing whitespace from lines of a buffer before saving it.
- Setting: `remove_trailing_whitespace_on_save`
- Default: `true`

**Options**

`boolean` values

## Resize All Panels In Dock

- Description: Whether to resize all the panels in a dock when resizing the dock. Can be a combination of "left", "right" and "bottom".
- Setting: `resize_all_panels_in_dock`
- Default: `["left"]`

**Options**

List of strings containing any combination of:

- `"left"`: Resize left dock panels together
- `"right"`: Resize right dock panels together
- `"bottom"`: Resize bottom dock panels together

## Reveal if Open {#reveal-if-open}

- Description: Reveal an already-open file in its existing pane instead of opening it in the active pane, unless the operation explicitly selects a destination pane.
- Setting: `reveal_if_open`
- Default: `false`

**Options**

`boolean` values

## Restore on File Reopen

- Description: Whether to attempt to restore previous file's state when opening it again. The state is stored per pane.
- Setting: `restore_on_file_reopen`
- Default: `true`

**Options**

`boolean` values

## Restore on Startup

- Description: Controls session restoration on startup.
- Setting: `restore_on_startup`
- Default: `last_session`

**Options**

1. Restore all workspaces that were open when quitting Zed:

```json [settings]
{
  "restore_on_startup": "last_session"
}
```

2. Restore the workspace that was closed last:

```json [settings]
{
  "restore_on_startup": "last_workspace"
}
```

3. Always start with an empty editor:

```json [settings]
{
  "restore_on_startup": "empty_tab"
}
```

4. Always start with the welcome launchpad:

```json [settings]
{
  "restore_on_startup": "launchpad"
}
```

## Scroll Beyond Last Line

- Description: Whether the editor will scroll beyond the last line
- Setting: `scroll_beyond_last_line`
- Default: `"one_page"`

**Options**

1. Scroll one page beyond the last line by one page:

```json [settings]
{
  "scroll_beyond_last_line": "one_page"
}
```

2. The editor will scroll beyond the last line by the same amount of lines as `vertical_scroll_margin`:

```json [settings]
{
  "scroll_beyond_last_line": "vertical_scroll_margin"
}
```

3. The editor will not scroll beyond the last line:

```json [settings]
{
  "scroll_beyond_last_line": "off"
}
```

**Options**

`boolean` values

## Scroll Sensitivity

- Description: Scroll sensitivity multiplier. This multiplier is applied to both the horizontal and vertical delta values while scrolling.
- Setting: `scroll_sensitivity`
- Default: `1.0`

**Options**

Positive `float` values

### Mouse Wheel Zoom

- Description: Whether to zoom the editor font size with the mouse wheel while holding the primary modifier key (Cmd on macOS, Ctrl on other platforms).
- Setting: `mouse_wheel_zoom`
- Default: `false`

**Options**

`boolean` values

### Fast Scroll Sensitivity

- Description: Scroll sensitivity multiplier for fast scrolling. This multiplier is applied to both the horizontal and vertical delta values while scrolling. Fast scrolling happens when a user holds the alt or option key while scrolling.
- Setting: `fast_scroll_sensitivity`
- Default: `4.0`

**Options**

Positive `float` values

### Horizontal Scroll Margin

- Description: The number of characters to keep on either side when scrolling with the mouse
- Setting: `horizontal_scroll_margin`
- Default: `5`

**Options**

Non-negative `integer` values

### Vertical Scroll Margin

- Description: The number of lines to keep above/below the cursor when scrolling with the keyboard
- Setting: `vertical_scroll_margin`
- Default: `3`

**Options**

Non-negative `integer` values

## Sticky Scroll {#sticky-scroll}

- Description: Keep enclosing scopes visible at the top of the editor while scrolling.
- Setting: `sticky_scroll`
- Default:

```json [settings]
{
  "sticky_scroll": {
    "enabled": false
  }
}
```

This is separate from `project_panel.sticky_scroll`, which controls sticky folders in the Project Panel.

## Search

- Description: Search options to enable by default when opening new project and buffer searches.
- Setting: `search`
- Default:

```json [settings]
{
  "search": {
    "button": true,
    "whole_word": false,
    "case_sensitive": false,
    "include_ignored": false,
    "regex": false,
    "center_on_match": false,
    "search_on_type": true
  }
}
```

### Button

- Description: Whether to show the project search button in the status bar.
- Setting: `button`
- Default: `true`

### Whole Word

- Description: Whether to only match on whole words.
- Setting: `whole_word`
- Default: `false`

### Case Sensitive

- Description: Whether to match case sensitively. This setting affects both
  searches and editor actions like "Select Next Occurrence", "Select Previous
  Occurrence", and "Select All Occurrences".
- Setting: `case_sensitive`
- Default: `false`

### Include Ignore

- Description: Whether to include gitignored files and files matching `file_search_exclusions` in search results.
- Setting: `include_ignored`
- Default: `false`

### Regex

- Description: Whether to interpret the search query as a regular expression.
- Setting: `regex`
- Default: `false`

### Center On Match

- Description: Whether to center the cursor on each search match when navigating.
- Setting: `center_on_match`
- Default: `false`

### Search On Type

- Description: Start searching as you type in project search, without pressing Enter.
- Setting: `search_on_type`
- Default: `true`

## Search Wrap

- Description: If `search_wrap` is disabled, search results do not wrap around the end of the file
- Setting: `search_wrap`
- Default: `true`

## Seed Search Query From Cursor

- Description: When to populate a new search's query based on the text under the cursor.
- Setting: `seed_search_query_from_cursor`
- Default: `always`

**Options**

1. `always` always populate the search query with the word under the cursor
2. `selection` only populate the search query when there is text selected
3. `never` never populate the search query

## Semantic Tokens

- Description: Controls how [semantic tokens](../semantic-tokens.md) from language servers are used for syntax highlighting.
- Setting: `semantic_tokens`
- Default: `off`

**Options**

1. `off`: Do not request semantic tokens from language servers.
2. `combined`: Use LSP semantic tokens together with tree-sitter highlighting.
3. `full`: Use LSP semantic tokens exclusively, replacing tree-sitter highlighting.

To enable semantic tokens globally:

```json [settings]
{
  "semantic_tokens": "combined"
}
```

To enable semantic tokens for a specific language:

```json [settings]
{
  "languages": {
    "Rust": {
      "semantic_tokens": "full"
    }
  }
}
```

May require language server restart to properly apply.

## LSP Folding Ranges

- Description: Controls whether folding ranges from language servers are used instead of tree-sitter and indent-based folding. Tree-sitter and indent-based folding is the default; it is used as a fallback when LSP folding data is not returned or this setting is turned off.
- Setting: `document_folding_ranges`
- Default: `off`

**Options**

1. `off`: Use tree-sitter and indent-based folding.
2. `on`: Use LSP folding wherever possible, falling back to tree-sitter and indent-based folding when no results were returned by the server.

To enable LSP folding ranges globally:

```json [settings]
{
  "document_folding_ranges": "on"
}
```

To enable LSP folding ranges for a specific language:

```json [settings]
{
  "languages": {
    "Rust": {
      "document_folding_ranges": "on"
    }
  }
}
```

## LSP Document Symbols

- Description: Controls the source of document symbols used for outlines and breadcrumbs. This is an LSP feature — when enabled, tree-sitter is not used for document symbols, and the language server's `textDocument/documentSymbol` response is used instead.
- Setting: `document_symbols`
- Default: `off`

**Options**

1. `off`: Use tree-sitter queries to compute document symbols.
2. `on`: Use the language server's `textDocument/documentSymbol` LSP response. When enabled, tree-sitter is not used for document symbols.

To enable LSP document symbols globally:

```json [settings]
{
  "document_symbols": "on"
}
```

To enable LSP document symbols for a specific language:

```json [settings]
{
  "languages": {
    "Rust": {
      "document_symbols": "on"
    }
  }
}
```

## Use Smartcase Search

- Description: When enabled, automatically adjusts search case sensitivity based on your query. If your search query contains any uppercase letters, the search becomes case-sensitive; if it contains only lowercase letters, the search becomes case-insensitive. \
  This applies to both in-file searches and project-wide searches.
- Setting: `use_smartcase_search`
- Default: `false`

**Options**

`boolean` values

Examples:

- Searching for "function" would match "function", "Function", "FUNCTION", etc.
- Searching for "Function" would only match "Function", not "function" or "FUNCTION"

## Show Call Status Icon

- Description: Whether or not to show the call status icon in the status bar.
- Setting: `show_call_status_icon`
- Default: `true`

**Options**

`boolean` values

## Completions

- Description: Controls how completions are processed for this language.
- Setting: `completions`
- Default:

```json [settings]
{
  "completions": {
    "words": "fallback",
    "words_min_length": 3,
    "lsp": true,
    "lsp_fetch_timeout_ms": 0,
    "lsp_insert_mode": "replace_suffix"
  }
}
```

### Words

- Description: Controls how words are completed. For large documents, not all words may be fetched for completion.
- Setting: `words`
- Default: `fallback`

**Options**

1. `enabled` - Always fetch document's words for completions along with LSP completions
2. `fallback` - Only if LSP response errors or times out, use document's words to show completions
3. `disabled` - Never fetch or complete document's words for completions (word-based completions can still be queried via a separate action)

### Min Words Query Length

- Description: Minimum number of characters required to automatically trigger word-based completions.
  Before that value, it's still possible to trigger the words-based completion manually with the corresponding editor command.
- Setting: `words_min_length`
- Default: `3`

**Options**

Positive integer values

### LSP

- Description: Whether to fetch LSP completions or not.
- Setting: `lsp`
- Default: `true`

**Options**

`boolean` values

### LSP Fetch Timeout (ms)

- Description: When fetching LSP completions, determines how long to wait for a response of a particular server. When set to 0, waits indefinitely.
- Setting: `lsp_fetch_timeout_ms`
- Default: `0`

**Options**

`integer` values representing milliseconds

### LSP Insert Mode

- Description: Controls what range to replace when accepting LSP completions.
- Setting: `lsp_insert_mode`
- Default: `replace_suffix`

**Options**

1. `insert` - Replaces text before the cursor, using the `insert` range described in the LSP specification
2. `replace` - Replaces text before and after the cursor, using the `replace` range described in the LSP specification
3. `replace_subsequence` - Behaves like `"replace"` if the text that would be replaced is a subsequence of the completion text, and like `"insert"` otherwise
4. `replace_suffix` - Behaves like `"replace"` if the text after the cursor is a suffix of the completion, and like `"insert"` otherwise

## Show Completions On Input

- Description: Whether or not to show completions as you type.
- Setting: `show_completions_on_input`
- Default: `true`

**Options**

`boolean` values

## Show Completion Documentation

- Description: Whether to display inline and alongside documentation for items in the completions menu.
- Setting: `show_completion_documentation`
- Default: `true`

**Options**

`boolean` values

## Show Edit Predictions

- Description: Whether to show edit predictions as you type or manually by triggering `editor::ShowEditPrediction`.
- Setting: `show_edit_predictions`
- Default: `true`

**Options**

`boolean` values

## Show Whitespaces

- Description: Whether or not to render whitespace characters in the editor.
- Setting: `show_whitespaces`
- Default: `selection`

**Options**

1. `all`
2. `selection`
3. `none`
4. `boundary`

## Whitespace Map

- Description: Specify the characters used to render whitespace when show_whitespaces is enabled.
- Setting: `whitespace_map`
- Default:

```json [settings]
{
  "whitespace_map": {
    "space": "•",
    "tab": "→"
  }
}
```

## Soft Wrap

- Description: Whether or not to automatically wrap lines of text to fit editor / preferred width.
- Setting: `soft_wrap`
- Default: `none`

**Options**

1. `none` to avoid wrapping generally, unless the line is too long
2. `prefer_line` (deprecated, same as `none`)
3. `editor_width` to wrap lines that overflow the editor width
4. `bounded` to wrap lines at the minimum of `editor_width` and `preferred_line_length`

## Soft Wrap Indent

- Description: How to indent soft-wrapped continuation lines.
- Setting: `soft_wrap_indent`
- Default: `same`

**Options**

1. `none` to start continuation lines at column 0
2. `same` to match the original line's indentation
3. `extra_one` to add 1 extra indent level beyond the original line
4. `extra_two` to add 2 extra indent levels beyond the original line

## Show Wrap Guides

- Description: Whether to show wrap guides (vertical rulers) in the editor. Setting this to true will show a guide at the 'preferred_line_length' value if 'soft_wrap' is set to 'preferred_line_length', and will show any additional guides as specified by the 'wrap_guides' setting.
- Setting: `show_wrap_guides`
- Default: `true`

**Options**

`boolean` values

## Use On Type Format

- Description: Whether to use additional LSP queries to format (and amend) the code after every "trigger" symbol input, defined by LSP server capabilities
- Setting: `use_on_type_format`
- Default: `true`

**Options**

`boolean` values

## Use Auto Surround

- Description: Whether to automatically surround selected text when typing opening parenthesis, bracket, brace, single or double quote characters. For example, when you select text and type '(', Zed will surround the text with ().
- Setting: `use_auto_surround`
- Default: `true`

**Options**

`boolean` values

## Use System Path Prompts

- Description: Whether to use the system provided dialogs for Open and Save As. When set to false, Zed will use the built-in keyboard-first pickers.
- Setting: `use_system_path_prompts`
- Default: `true`

**Options**

`boolean` values

## Use System Prompts

- Description: Whether to use the system provided dialogs for prompts, such as confirmation prompts. When set to false, Zed will use its built-in prompts. Note that on Linux, this option is ignored and Zed will always use the built-in prompts.
- Setting: `use_system_prompts`
- Default: `true`

**Options**

`boolean` values

## Wrap Guides (Vertical Rulers)

- Description: Where to display vertical rulers as wrap-guides. Disable by setting `show_wrap_guides` to `false`.
- Setting: `wrap_guides`
- Default: []

**Options**

List of `integer` column numbers

## Tab Size

- Description: The number of spaces to use for each tab character.
- Setting: `tab_size`
- Default: `4`

**Options**

`integer` values

## Tasks

- Description: Configuration for tasks that can be run within Zed
- Setting: `tasks`
- Default:

```json [settings]
{
  "tasks": {
    "variables": {},
    "enabled": true,
    "prefer_lsp": true
  }
}
```

**Options**

- `variables`: Custom variables for task configuration
- `enabled`: Whether tasks are enabled
- `prefer_lsp`: Whether to prefer LSP-provided tasks over Zed language extension ones

## Telemetry

- Description: Control what info is collected by Zed.
- Setting: `telemetry`
- Default:

```json [settings]
{
  "telemetry": {
    "diagnostics": true,
    "metrics": true,
    "anthropic_retention": false
  }
}
```

**Options**

### Diagnostics

- Description: Setting for sending debug-related data, such as crash reports.
- Setting: `diagnostics`
- Default: `true`

**Options**

`boolean` values

### Metrics

- Description: Setting for sending anonymized usage data, such as what languages you're using Zed with.
- Setting: `metrics`
- Default: `true`

**Options**

`boolean` values

### Anthropic Retention {#telemetry-anthropic-retention}

- Description: Allow requests to Anthropic models that cannot be offered with Zero Data Retention.
- Setting: `anthropic_retention`
- Default: `false`

**Options**

`boolean` values

## Terminal

- Description: Configuration for the terminal.
- Setting: `terminal`
- Default:

```json [settings]
{
  "terminal": {
    "alternate_scroll": "on",
    "blinking": "terminal_controlled",
    "copy_on_select": false,
    "keep_selection_on_copy": true,
    "open_links_in_mouse_mode": true,
    "dock": "bottom",
    "starts_open": false,
    "default_width": 640,
    "default_height": 320,
    "detect_venv": {
      "on": {
        "directories": [".env", "env", ".venv", "venv"],
        "activate_script": "default",
        "conda_manager": "auto"
      }
    },
    "env": {},
    "font_family": null,
    "font_features": null,
    "font_size": null,
    "line_height": "standard",
    "minimum_contrast": 45,
    "option_as_meta": false,
    "button": true,
    "shell": "system",
    "scroll_multiplier": 1.0,
    "toolbar": {
      "breadcrumbs": false
    },
    "working_directory": "current_project_directory",
    "scrollbar": {
      "show": null
    }
  }
}
```

### Terminal: Sizing and Behavior {#terminal-sizing-and-behavior}

These settings belong inside the `terminal` object.

| Setting                    | Default | Description                                                                                                                          |
| -------------------------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `flexible`                 | `true`  | Use flexible, proportional width when docked to the left or right.                                                                   |
| `default_width`            | `640`   | Default width in pixels when docked to the left or right with fixed sizing.                                                          |
| `default_height`           | `320`   | Default height in pixels when docked to the bottom.                                                                                  |
| `font_weight`              | `400`   | Font weight in CSS units, from `100` to `900`.                                                                                       |
| `max_scroll_history_lines` | `10000` | Scrollback line limit for non-task terminals, capped at `100000`; `0` disables scrollback. Changes apply to newly created terminals. |
| `show_count_badge`         | `false` | Show the number of open terminals on the panel icon.                                                                                 |
| `bell`                     | `"off"` | Use `"system"` to play the OS alert sound for the terminal bell, or `"off"` for silence.                                             |

### Terminal: Dock

- Description: Control the position of the dock
- Setting: `dock`
- Default: `bottom`

**Options**

`"bottom"`, `"left"` or `"right"`

### Terminal: Starts Open

- Description: Whether the terminal panel should open on startup.
- Setting: `starts_open`
- Default: `false`

**Options**

`boolean` values

```json [settings]
{
  "terminal": {
    "starts_open": true
  }
}
```

### Terminal: Alternate Scroll

- Description: Set whether Alternate Scroll mode (DECSET code: `?1007`) is active by default. Alternate Scroll mode converts mouse scroll events into up / down key presses when in the alternate screen (e.g. when running applications like vim or less). The terminal can still set and unset this mode with ANSI escape codes.
- Setting: `alternate_scroll`
- Default: `on`

**Options**

1. Default alternate scroll mode to off

```json [settings]
{
  "terminal": {
    "alternate_scroll": "off"
  }
}
```

2. Default alternate scroll mode to on

```json [settings]
{
  "terminal": {
    "alternate_scroll": "on"
  }
}
```

### Terminal: Blinking

- Description: Set the cursor blinking behavior in the terminal
- Setting: `blinking`
- Default: `terminal_controlled`

**Options**

1. Never blink the cursor, ignore the terminal mode

```json [settings]
{
  "terminal": {
    "blinking": "off"
  }
}
```

2. Default the cursor blink to off, but allow the terminal to turn blinking on

```json [settings]
{
  "terminal": {
    "blinking": "terminal_controlled"
  }
}
```

3. Always blink the cursor, ignore the terminal mode

```json [settings]
{
  "terminal": {
    "blinking": "on"
  }
}
```

### Terminal: Copy On Select

- Description: Whether or not selecting text in the terminal will automatically copy to the system clipboard.
- Setting: `copy_on_select`
- Default: `false`

**Options**

`boolean` values

**Example**

```json [settings]
{
  "terminal": {
    "copy_on_select": true
  }
}
```

### Terminal: Cursor Shape

- Description: Controls the visual shape of the cursor in the terminal.
- Setting: `cursor_shape`
- Default: `block`

**Options**

1. A block that surrounds the following character

```json [settings]
{
  "terminal": {
    "cursor_shape": "block"
  }
}
```

2. A vertical bar

```json [settings]
{
  "terminal": {
    "cursor_shape": "bar"
  }
}
```

3. An underline / underscore that runs along the following character

```json [settings]
{
  "terminal": {
    "cursor_shape": "underline"
  }
}
```

4. A box drawn around the following character

```json [settings]
{
  "terminal": {
    "cursor_shape": "hollow"
  }
}
```

### Terminal: Keep Selection On Copy

- Description: Whether or not to keep the selection in the terminal after copying text.
- Setting: `keep_selection_on_copy`
- Default: `true`

**Options**

`boolean` values

**Example**

```json [settings]
{
  "terminal": {
    "keep_selection_on_copy": false
  }
}
```

### Terminal: Open Links In Mouse Mode

- Description: Whether cmd-click (ctrl-click on Linux and Windows) opens hyperlinks even when the terminal application has enabled mouse reporting (e.g. vim with `mouse=a`, htop). When `false`, these clicks are forwarded to the application instead, and hyperlinks can still be opened with shift-cmd-click (shift-ctrl-click).
- Setting: `open_links_in_mouse_mode`
- Default: `true`

**Options**

`boolean` values

**Example**

```json [settings]
{
  "terminal": {
    "open_links_in_mouse_mode": false
  }
}
```

### Terminal: Env

- Description: Any key-value pairs added to this object will be added to the terminal's environment. Keys must be unique, use `:` to separate multiple values in a single variable
- Setting: `env`
- Default: `{}`

**Example**

```json [settings]
{
  "terminal": {
    "env": {
      "ZED": "1",
      "KEY": "value1:value2"
    }
  }
}
```

### Terminal: Font Size

- Description: What font size to use for the terminal. When not set defaults to matching the editor's font size
- Setting: `font_size`
- Default: `null`

**Options**

`integer` values

```json [settings]
{
  "terminal": {
    "font_size": 15
  }
}
```

### Terminal: Font Family

- Description: What font to use for the terminal. When not set, defaults to matching the editor's font.
- Setting: `font_family`
- Default: `null`

**Options**

The name of any font family installed on the user's system

```json [settings]
{
  "terminal": {
    "font_family": "Berkeley Mono"
  }
}
```

### Terminal: Font Fallbacks

- Description: The font fallbacks to use for text in the terminal. Uses the buffer's font fallback if unset.
- Setting: "font_fallbacks"
- Default: `null`

**Options**

For example, to use Nerd Font as a fallback, add the following to your settings:

```json [settings]
{
  "terminal": {
    "font_fallbacks": ["Nerd Font"]
  }
}
```

### Terminal: Font Features

- Description: What font features to use for the terminal. When not set, defaults to matching the editor's font features.
- Setting: `font_features`
- Default: `null`
- Platform: macOS and Windows.

**Options**

See Buffer Font Features

```json [settings]
{
  "terminal": {
    "font_features": {
      "calt": false
      // See Buffer Font Features for more features
    }
  }
}
```

### Terminal: Line Height

- Description: Set the terminal's line height.
- Setting: `line_height`
- Default: `standard`

**Options**

1. Use a line height that's `comfortable` for reading, 1.618.

```json [settings]
{
  "terminal": {
    "line_height": "comfortable"
  }
}
```

2. Use a `standard` line height, 1.3. This option is useful for TUIs, particularly if they use box characters. (default)

```json [settings]
{
  "terminal": {
    "line_height": "standard"
  }
}
```

3.  Use a custom line height.

```json [settings]
{
  "terminal": {
    "line_height": {
      "custom": 2
    }
  }
}
```

### Terminal: Minimum Contrast

- Description: Controls the minimum contrast between foreground and background colors in the terminal. Uses the APCA (Accessible Perceptual Contrast Algorithm) for color adjustments. Set this to 0 to disable this feature.
- Setting: `minimum_contrast`
- Default: `45`

**Options**

`integer` values from 0 to 106. Common recommended values:

- `0`: No contrast adjustment
- `45`: Minimum for large fluent text (default)
- `60`: Minimum for other content text
- `75`: Minimum for body text
- `90`: Preferred for body text

```json [settings]
{
  "terminal": {
    "minimum_contrast": 45
  }
}
```

### Terminal: Option As Meta

- Description: Re-interprets the option keys to act like a 'meta' key, like in Emacs.
- Setting: `option_as_meta`
- Default: `false`

**Options**

`boolean` values

```json [settings]
{
  "terminal": {
    "option_as_meta": true
  }
}
```

### Terminal: Shell

- Description: What shell to use when launching the terminal.
- Setting: `shell`
- Default: `system`

**Options**

1. Use the system's default terminal configuration (usually the `/etc/passwd` file).

```json [settings]
{
  "terminal": {
    "shell": "system"
  }
}
```

2. A program to launch:

```json [settings]
{
  "terminal": {
    "shell": {
      "program": "sh"
    }
  }
}
```

3. A program with arguments:

```json [settings]
{
  "terminal": {
    "shell": {
      "with_arguments": {
        "program": "/bin/bash",
        "args": ["--login"]
      }
    }
  }
}
```

## Terminal: Detect Virtual Environments {#terminal-detect_venv}

- Description: Activate the [Python Virtual Environment](https://docs.python.org/3/library/venv.html), if one is found, in the terminal's working directory (as resolved by the `working_directory` setting), automatically activating the virtual environment.
- Setting: `detect_venv`
- Default:

```json [settings]
{
  "terminal": {
    "detect_venv": {
      "on": {
        // Default directories to search for virtual environments, relative
        // to the current working directory. We recommend overriding this
        // in your project's settings, rather than globally.
        "directories": [".env", "env", ".venv", "venv"],
        // Can also be `csh`, `fish`, and `nushell`
        "activate_script": "default"
      }
    }
  }
}
```

Disable with:

```json [settings]
{
  "terminal": {
    "detect_venv": "off"
  }
}
```

`detect_venv.on.conda_manager` selects the Conda manager: `"auto"` (default), `"conda"`, `"mamba"`, or `"micromamba"`.

### Terminal: Scroll Multiplier

- Description: The multiplier for scrolling speed in the terminal when using mouse wheel or trackpad.
- Setting: `scroll_multiplier`
- Default: `1.0`

**Options**

Positive floating point values. Values less than or equal to 0 will be clamped to a minimum of 0.01.

**Example**

```json
{
  "terminal": {
    "scroll_multiplier": 5.0
  }
}
```

## Terminal: Toolbar

- Description: Whether or not to show various elements in the terminal toolbar.
- Setting: `toolbar`
- Default:

```json [settings]
{
  "terminal": {
    "toolbar": {
      "breadcrumbs": false
    }
  }
}
```

**Options**

At the moment, only the `breadcrumbs` option is available, it controls displaying of the terminal title that can be changed via `PROMPT_COMMAND`.

If the terminal title is empty, the breadcrumbs won't be shown.

The shell running in the terminal needs to be configured to emit the title.

Example command to set the title: `echo -e "\e]2;New Title\007";`

### Terminal: Button

- Description: Control to show or hide the terminal button in the status bar
- Setting: `button`
- Default: `true`

**Options**

`boolean` values

```json [settings]
{
  "terminal": {
    "button": false
  }
}
```

### Terminal: Working Directory

- Description: What working directory to use when launching the terminal.
- Setting: `working_directory`
- Default: `"current_project_directory"`

**Options**

1. Use the current file's directory, falling back to the project directory, then the first project in the workspace.

```json [settings]
{
  "terminal": {
    "working_directory": "current_file_directory"
  }
}
```

2. Use the current file's project directory. Fallback to the first project directory strategy if unsuccessful.

```json [settings]
{
  "terminal": {
    "working_directory": "current_project_directory"
  }
}
```

3. Use the first project in this workspace's directory. Fallback to using this platform's home directory.

```json [settings]
{
  "terminal": {
    "working_directory": "first_project_directory"
  }
}
```

4. Always use this platform's home directory if it can be found.

```json [settings]
{
  "terminal": {
    "working_directory": "always_home"
  }
}
```

5. Always use a specific directory. This value will be shell expanded. If this path is not a valid directory the terminal will default to this platform's home directory.

```json [settings]
{
  "terminal": {
    "working_directory": {
      "always": {
        "directory": "~/zed/projects/"
      }
    }
  }
}
```

### Terminal: Path Hyperlink Regexes

- Setting: `path_hyperlink_regexes`
- Description: Regexes used to identify paths for hyperlink navigation.
- Default:

```json [settings]
{
  "terminal": {
    "path_hyperlink_regexes": [
      // Python-style diagnostics
      "File \"(?<path>[^\"]+)\", line (?<line>[0-9]+)",
      // Common path syntax with optional line, column, description, trailing punctuation, or
      // surrounding symbols or quotes
      [
        "(?x)",
        "(?<path>",
        "    (",
        "        # multi-char path: first char (not opening delimiter, space, or box drawing char)",
        "        [^({\\[<\"'`\\ \\u2500-\\u257F]",
        "        # middle chars: non-space, and colon/paren only if not followed by digit/paren/space",
        "        ([^\\ :(]|[:(][^0-9()\\ ])*",
        "        # last char: not closing delimiter or colon",
        "        [^()}\\]>\"'`.,;:\\ ]",
        "    |",
        "        # single-char path: not delimiter, punctuation, space, or box drawing char",
        "        [^(){}\\[\\]<>\"'`.,;:\\ \\u2500-\\u257F]",
        "    )",
        "    # optional line/column suffix (included in path for PathWithPosition::parse_str)",
        "    (:+[0-9]+(:[0-9]+)?|:?\\([0-9]+([,:]?[0-9]+)?\\))?",
        ")"
      ]
    ]
  }
}
```

Use `"..."` to add regexes without repeating Zed's defaults. In project settings, it extends the user or parent configuration value. Omit `"..."` to replace the inherited list. Set `[]` to clear it. Omitting this setting keeps the inherited list.

```json [settings]
{
  "terminal": {
    "path_hyperlink_regexes": [
      "\\s+(-->|:::|at) (?<link>(?<path>.+?))(:$|$)",
      "\\s+(Compiling|Checking|Documenting) [^(]+\\((?<link>(?<path>.+))\\)",
      "..."
    ]
  }
}
```

Inherited regexes are inserted at `"..."`, and duplicates keep their first occurrence. Regexes are duplicates when their text is identical after joining multiline entries with newlines.

Each regex can be a single string or an array of strings joined with newlines. The marker is recognized only as a top-level string. To use `...` as a regex matching three characters, write `["..."]` as an entry. A `"..."` line inside a multiline entry is always regex text.

The optional named capture `path` selects the hyperlink target. Without it, the entire match is the target. With `path`, `line` and `column` specify the position. Without a captured `line`, built-in suffix processing parses `line:column` and `(line,column)` variants. The optional `link` capture selects the clickable text, otherwise the entire match is clickable.

Processing stops at the first regex that matches the terminal line, even if the cursor is outside its clickable text. Put more specific regexes before broader ones. Regexes use Rust's `regex` syntax. Invalid regexes are logged and ignored. The `path_hyperlink_timeout_ms` setting controls the discovery timeout. Setting it to `0` disables path hyperlinks.

### Terminal: Path Hyperlink Timeout (ms)

- Description: Maximum time to search for a path hyperlink. When set to 0, path hyperlinks are disabled.
- Setting: `path_hyperlink_timeout_ms`
- Default: `1`

## Jupyter {#jupyter}

> **Note:** The REPL and its Jupyter kernel integration are experimental.

- Description: Enable the [REPL](../repl.md), which runs code through Jupyter kernels, and choose preferred kernels.
- Setting: `jupyter`
- Default:

```json [settings]
{
  "jupyter": {
    "enabled": true,
    "kernel_selections": {}
  }
}
```

Set `enabled` to `false` to disable the REPL commands.
Map language code-fence names, such as `python`, to installed kernel names in `kernel_selections`.
Kernels you pick in the UI and matching Python environments take precedence over these preferences, as described in [Changing Kernels](../repl.md#changing-kernels).

## REPL

- Description: Repl settings.
- Setting: `repl`
- Default:

```json [settings]
{
  "repl": {
    // Maximum number of columns to keep in REPL's scrollback buffer.
    // Clamped with [20, 512] range.
    "max_columns": 128,
    // Maximum number of lines to keep in REPL's scrollback buffer.
    // Clamped with [4, 256] range.
    "max_lines": 32,
    "output_max_height_lines": 0
  }
}
```

**Options**

- `output_max_height_lines`: Maximum visible output lines before scrolling, or `0` for no height limit.

Image output width follows `max_columns`.

## Text Rendering Mode {#text-rendering-mode}

- Description: Antialiasing mode used for text rendering.
- Setting: `text_rendering_mode`
- Default: `"platform_default"`

**Options**

`"platform_default"`, `"subpixel"`, or `"grayscale"`.

Subpixel rendering is used only in opaque windows.
It is not available on macOS, and on Linux it requires a GPU that supports dual-source blending.
Where subpixel rendering is unavailable, Zed renders text in grayscale.

## Use Display P3 {#use-display-p3}

- Description: Use the Display P3 color space for newly opened windows on macOS.
- Setting: `use_display_p3`
- Default: `false`

**Options**

`boolean` values

## Theme

- Description: The theme setting can be specified in two forms - either as the name of a theme or as an object containing the `mode`, `dark`, and `light` themes for the Zed UI.
- Setting: `theme`
- Default:

```json [settings]
{
  "theme": {
    "mode": "system",
    "light": "One Light",
    "dark": "One Dark"
  }
}
```

### Theme Object

- Description: Specify the theme using an object that includes the `mode`, `dark`, and `light` themes.
- Setting: `theme`
- Default:

```json [settings]
{
  "theme": {
    "mode": "system",
    "dark": "One Dark",
    "light": "One Light"
  }
}
```

### Mode

- Description: Specify theme mode.
- Setting: `mode`
- Default: `system`

**Options**

1. Set the theme to dark mode

```json [settings]
{
  "theme": {
    "mode": "dark",
    "dark": "One Dark",
    "light": "One Light"
  }
}
```

2. Set the theme to light mode

```json [settings]
{
  "theme": {
    "mode": "light",
    "dark": "One Dark",
    "light": "One Light"
  }
}
```

3. Set the theme to system mode

```json [settings]
{
  "theme": {
    "mode": "system",
    "dark": "One Dark",
    "light": "One Light"
  }
}
```

### Dark

- Description: The name of the dark Zed theme to use for the UI.
- Setting: `dark`
- Default: `One Dark`

**Options**

Run the {#action theme_selector::Toggle} action in the command palette to see a current list of valid theme names.

### Light

- Description: The name of the light Zed theme to use for the UI.
- Setting: `light`
- Default: `One Light`

**Options**

Run the {#action theme_selector::Toggle} action in the command palette to see a current list of valid theme names.

## Title Bar

- Description: Whether or not to show various elements in the title bar
- Setting: `title_bar`
- Default:

```json [settings]
{
  "title_bar": {
    "show": "always",
    "show_branch_status_icon": false,
    "show_branch_name": true,
    "show_worktree_name": true,
    "show_project_items": true,
    "show_onboarding_banner": true,
    "show_user_picture": true,
    "show_user_menu": true,
    "show_sign_in": true,
    "show_menus": false,
    "open_menus_on_hover": false,
    "button_layout": "platform_default"
  }
}
```

**Options**

- `show`: When to show the title bar: `"always"` (default), `"never"`, or `"hide_in_full_screen"`.
- `show_branch_status_icon`: Whether to show git status indicators on the branch icon in the titlebar
- `show_branch_name`: Whether to show the branch name button in the titlebar
- `show_worktree_name`: Whether to show the worktree name button in the titlebar
- `show_project_items`: Whether to show the project host and name in the titlebar
- `show_onboarding_banner`: Whether to show onboarding banners in the titlebar
- `show_user_picture`: Whether to show user picture in the titlebar
- `show_user_menu`: Whether to show the user menu button in the titlebar (the one that displays your avatar by default and contains options like Settings, Keymap, Themes, etc.)
- `show_sign_in`: Whether to show the sign in button in the titlebar
- `show_menus`: Whether to show the menus in the titlebar
- `open_menus_on_hover`: Whether to open title-bar menus on hover. Once a menu is open, hovering always switches between menus.
- `button_layout`: The layout of window control buttons in the title bar (Linux only). Can be set to `"platform_default"` to follow the system setting, `"standard"` to use Zed's built-in layout, or a custom format like `"close:minimize,maximize"`

## Window Title Format

- Description: Template for the window title. Use `${separator}` to insert a
  separator that is omitted when adjacent variables are empty. The collaboration
  indicator, when present, is appended after the rendered template. If the
  template renders to nothing (for example `${branch}` outside a Git
  repository), the default template is used instead.
- Setting: `window_title_format`
- Default: `"${projectName}${separator}${fileName}"`

Available variables:

| Variable       | Description                                           |
| -------------- | ----------------------------------------------------- |
| `projectName`  | Name of the current project                           |
| `fileName`     | Name of the active file (e.g. `main.rs`)              |
| `filePath`     | Absolute path of the active file                      |
| `relativePath` | Path of the active file relative to its worktree root |
| `fileStem`     | File name without extension (e.g. `main`)             |
| `remoteName`   | Display name of the remote connection, if any         |
| `remoteHost`   | Host of the remote connection, if any                 |
| `appName`      | Zed release channel name (e.g. `Zed`, `Zed Nightly`)  |
| `branch`       | Git branch checked out in the active repository       |
| `separator`    | Separator string, omitted when neighbors are empty    |

```json [settings]
{
  "window_title_format": "${projectName}${separator}${fileName}"
}
```

## Window Title Separator

- Description: The string substituted for `${separator}` in the window title
  format. Include any surrounding whitespace in the value.
- Setting: `window_title_separator`
- Default: `" — "`

```json [settings]
{
  "window_title_separator": " — "
}
```

## Window Decorations

- Description: Controls whether Zed or the window manager or compositor draws window decorations.
- Setting: `window_decorations`
- Default: `"client"`

**Options**

1. To have Zed draw its own window decorations, use `"client"`:

```json [settings]
{
  "window_decorations": "client"
}
```

2. To have the window manager or compositor draw the window decorations, use `"server"`:

```json [settings]
{
  "window_decorations": "server"
}
```

> Note: This setting only affects Linux. GNOME Wayland does not support server-side decorations. Changes only apply to newly created windows. Restart Zed to apply the setting to all windows.

## Vim

- Description: Whether or not to enable vim mode.
- Setting: `vim_mode`
- Default: `false`

### Vim Settings {#vim-settings}

- Description: Configure Vim behavior separately from the `vim_mode` switch.
- Setting: `vim`
- Default:

```json [settings]
{
  "vim": {
    "default_mode": "normal",
    "toggle_relative_line_numbers": false,
    "use_system_clipboard": "always",
    "use_smartcase_find": false,
    "use_regex_search": true,
    "gdefault": false,
    "highlight_on_yank_duration": 200,
    "custom_digraphs": {},
    "show_edit_predictions_in_normal_mode": false,
    "cursor_shape": {
      "normal": "block",
      "replace": "underline",
      "visual": "block",
      "insert": "inherit"
    }
  }
}
```

`default_mode` accepts `"normal"` or `"insert"`.
`show_edit_predictions_in_normal_mode` enables predictions in normal mode in addition to insert and replace modes.
Each `cursor_shape` accepts `"block"`, `"bar"`, `"underline"`, or `"hollow"`; insert mode also accepts `"inherit"` to use the editor's `cursor_shape`.
See [Changing Vim Mode Settings](../vim.md#changing-vim-mode-settings) for a more comprehensive overview.

## Which-key Menu

- Description: Show matching bindings while a multi-stroke binding is pending.
- Setting: `which_key`
- Default:

```json [settings]
{
  "which_key": {
    "enabled": false,
    "delay_ms": 1000
  }
}
```

**Options**

- `enabled`: Whether to show the which-key menu. When enabled, the pending keystrokes indicator remains visible, but its binding preview popover is disabled.
- `delay_ms`: How long Zed waits before showing the menu, in milliseconds.

## When Closing With No Tabs

- Description: Whether the window should be closed when using 'close active item' on a window with no tabs
- Setting: `when_closing_with_no_tabs`
- Default: `"platform_default"`

**Options**

1. Use platform default behavior:

```json [settings]
{
  "when_closing_with_no_tabs": "platform_default"
}
```

2. Always close the window:

```json [settings]
{
  "when_closing_with_no_tabs": "close_window"
}
```

3. Never close the window:

```json [settings]
{
  "when_closing_with_no_tabs": "keep_window_open"
}
```

## Project Panel

- Description: Customize project panel
- Setting: `project_panel`
- Default:

```json [settings]
{
  "project_panel": {
    "button": true,
    "default_width": 240,
    "dock": "right",
    "entry_spacing": "comfortable",
    "file_icons": true,
    "folder_indicator": "icon",
    "git_status": true,
    "indent_size": 20,
    "auto_reveal_entries": true,
    "auto_fold_dirs": true,
    "bold_folder_labels": false,
    "drag_and_drop": true,
    "scrollbar": {
      "show": null,
      "horizontal_scroll": true
    },
    "sticky_scroll": true,
    "show_diagnostics": "all",
    "indent_guides": {
      "show": "always"
    },
    "sort_mode": "directories_first",
    "sort_order": "default",
    "hide_gitignore": false,
    "title_tooltip_delay": "default",
    "diagnostic_badges": false,
    "git_status_indicator": false,
    "hide_root": false,
    "hide_hidden": false,
    "starts_open": true,
    "auto_open": {
      "on_create": true,
      "on_paste": true,
      "on_drop": true
    }
  }
}
```

### Visibility and Indicators {#project-panel-visibility-and-indicators}

These settings belong inside the `project_panel` object.

| Setting                | Default     | Description                                                                                                          |
| ---------------------- | ----------- | -------------------------------------------------------------------------------------------------------------------- |
| `hide_gitignore`       | `false`     | Hide Git-ignored entries.                                                                                            |
| `title_tooltip_delay`  | `"default"` | Title tooltip delay: `"default"` for 1500 ms, `"disabled"`, or `{"custom": 500}` for a custom delay in milliseconds. |
| `diagnostic_badges`    | `false`     | Show error and warning count badges next to file names.                                                              |
| `git_status_indicator` | `false`     | Show Git status indicators next to file names.                                                                       |

### Dock

- Description: Control the position of the dock
- Setting: `dock`
- Default: `right`

**Options**

1. Default dock position to left

```json [settings]
{
  "project_panel": {
    "dock": "left"
  }
}
```

2. Default dock position to right

```json [settings]
{
  "project_panel": {
    "dock": "right"
  }
}
```

### Entry Spacing

- Description: Spacing between worktree entries
- Setting: `entry_spacing`
- Default: `comfortable`

**Options**

1. Comfortable entry spacing

```json [settings]
{
  "project_panel": {
    "entry_spacing": "comfortable"
  }
}
```

2. Standard entry spacing

```json [settings]
{
  "project_panel": {
    "entry_spacing": "standard"
  }
}
```

### Git Status

- Description: Indicates newly created and updated files
- Setting: `git_status`
- Default: `true`

**Options**

1. Default enable git status

```json [settings]
{
  "project_panel": {
    "git_status": true
  }
}
```

2. Default disable git status

```json [settings]
{
  "project_panel": {
    "git_status": false
  }
}
```

### Default Width

- Description: Customize default width taken by project panel
- Setting: `default_width`
- Default: `240`

**Options**

`float` values

### Auto Reveal Entries

- Description: Whether to reveal it in the project panel automatically, when a corresponding project entry becomes active. Gitignored entries are never auto revealed.
- Setting: `auto_reveal_entries`
- Default: `true`

**Options**

1. Enable auto reveal entries

```json [settings]
{
  "project_panel": {
    "auto_reveal_entries": true
  }
}
```

2. Disable auto reveal entries

```json [settings]
{
  "project_panel": {
    "auto_reveal_entries": false
  }
}
```

### Auto Fold Dirs

- Description: Whether to fold directories automatically when directory has only one directory inside.
- Setting: `auto_fold_dirs`
- Default: `true`

**Options**

1. Enable auto fold dirs

```json [settings]
{
  "project_panel": {
    "auto_fold_dirs": true
  }
}
```

2. Disable auto fold dirs

```json [settings]
{
  "project_panel": {
    "auto_fold_dirs": false
  }
}
```

### Bold Folder Labels

- Description: Whether to show folder names with bold text in the project panel.
- Setting: `bold_folder_labels`
- Default: `false`

**Options**

1. Enable bold folder labels

```json [settings]
{
  "project_panel": {
    "bold_folder_labels": true
  }
}
```

2. Disable bold folder labels

```json [settings]
{
  "project_panel": {
    "bold_folder_labels": false
  }
}
```

### Indent Size

- Description: Amount of indentation (in pixels) for nested items.
- Setting: `indent_size`
- Default: `20`

### Indent Guides: Show

- Description: Whether to show indent guides in the project panel.
- Setting: `indent_guides`
- Default:

```json [settings]
{
  "project_panel": {
    "indent_guides": {
      "show": "always"
    }
  }
}
```

**Options**

1. Show indent guides in the project panel

```json [settings]
{
  "project_panel": {
    "indent_guides": {
      "show": "always"
    }
  }
}
```

2. Hide indent guides in the project panel

```json [settings]
{
  "project_panel": {
    "indent_guides": {
      "show": "never"
    }
  }
}
```

### Scrollbar

- Description: Scrollbar-related settings for the project panel.
- Setting: `scrollbar`
- Default:

```json [settings]
{
  "project_panel": {
    "scrollbar": {
      "show": null,
      "horizontal_scroll": true
    }
  }
}
```

**Options**

- `show`: Whether to show a scrollbar in the project panel. Possible values: null, "auto", "system", "always", "never". Inherits editor settings when absent, see its description for more details.
- `horizontal_scroll`: Whether to allow horizontal scrolling in the project panel. When `false`, the view is locked to the leftmost position and long file names are clipped.

### Sort Mode

- Description: Sort order for entries in the project panel
- Setting: `sort_mode`
- Default: `directories_first`

**Options**

1. Show directories first, then files

```json [settings]
{
  "project_panel": {
    "sort_mode": "directories_first"
  }
}
```

2. Mix directories and files together

```json [settings]
{
  "project_panel": {
    "sort_mode": "mixed"
  }
}
```

3. Show files first, then directories

```json [settings]
{
  "project_panel": {
    "sort_mode": "files_first"
  }
}
```

### Sort Order

- Description: Whether to sort file and folder names case-sensitively in the project panel. This setting works in combination with `sort_mode`. `sort_mode` controls how files and directories are grouped (e.g., directories first), while this setting controls how names are compared within those groups.
- Setting: `sort_order`
- Default: `default`

**Options**

1. Case-insensitive natural sort with lowercase preferred in ties. Numbers in file names are compared by their numeric value (e.g., `file2` sorts before `file10`). Names that differ only in casing are sorted with lowercase first (e.g., `apple` before `Apple`).

```json [settings]
{
  "project_panel": {
    "sort_order": "default"
  }
}
```

2. Uppercase names are grouped before lowercase names, with case-insensitive natural sort within each group. Dot-prefixed names (e.g., `.gitignore`) sort before both groups. Accented uppercase letters like `É` are treated as uppercase.

```json [settings]
{
  "project_panel": {
    "sort_order": "upper"
  }
}
```

3. Lowercase names are grouped before uppercase names, with case-insensitive natural sort within each group. Dot-prefixed names sort before both groups.

```json [settings]
{
  "project_panel": {
    "sort_order": "lower"
  }
}
```

4. Pure Unicode codepoint comparison. No case folding and no natural number sorting. Uppercase ASCII letters (`A`–`Z`) sort before lowercase (`a`–`z`) as a natural consequence of their codepoint values. Accented characters like `É` (U+00C9) sort after all ASCII letters. Numbers are compared lexicographically (`file10` sorts before `file2`).

```json [settings]
{
  "project_panel": {
    "sort_order": "unicode"
  }
}
```

5. Files are grouped by their last extension (case-insensitive) in ascending order, with extensionless files, including dotfiles such as `.gitignore`, first. Dotfiles with a further suffix, such as `.config.json`, keep that extension. Files with the same extension are sorted by name using natural sort, and directories are placed according to `sort_mode`.

```json [settings]
{
  "project_panel": {
    "sort_order": "extension"
  }
}
```

### Auto Open

- Description: Control whether files are opened automatically after different creation flows in the project panel.
- Setting: `auto_open`
- Default:

```json [settings]
{
  "project_panel": {
    "auto_open": {
      "on_create": true,
      "on_paste": true,
      "on_drop": true
    }
  }
}
```

**Options**

- `on_create`: Whether to automatically open newly created files in the editor.
- `on_paste`: Whether to automatically open files after pasting or duplicating them.
- `on_drop`: Whether to automatically open files dropped from external sources.

## Agent

Visit [AI Quick Start](../ai/quick-start.md) under the AI section to learn more about AI setup.

These settings belong inside the `agent` object.
See [Agent Panel](#agent-panel) for width, flexible sizing, and Threads Sidebar settings.

| Setting                                | Default                                         | Description                                                                                                       |
| -------------------------------------- | ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `enabled`                              | `true`                                          | Enable the Agent Panel, unless `disable_ai` is enabled.                                                           |
| `button`                               | `true`                                          | Show the Agent Panel button in the status bar.                                                                    |
| `dock`                                 | `"left"`                                        | Dock on the `"left"`, `"right"`, or `"bottom"`.                                                                   |
| `default_height`                       | `320`                                           | Default height in pixels when bottom-docked.                                                                      |
| `max_idle_retained_threads`            | `5`                                             | Maximum eligible idle, reloadable threads retained in memory; `0` unloads every eligible idle thread.             |
| `limit_content_width`                  | `true`                                          | Constrain and center panel content using `max_content_width`.                                                     |
| `max_content_width`                    | `850`                                           | Content-width limit in pixels when `limit_content_width` is enabled.                                              |
| `default_model.provider`               | `"zed.dev"`                                     | Provider of the default model for new threads.                                                                    |
| `default_model.model`                  | `"claude-sonnet-4"`                             | Default model for new threads.                                                                                    |
| `default_model.enable_thinking`        | `false`                                         | Enable thinking for the default model.                                                                            |
| `model_parameters`                     | `[]`                                            | Temperature overrides with optional provider/model filters; the last matching entry wins.                         |
| `tool_permissions.default`             | `"confirm"`                                     | Fallback tool permission: `"allow"`, `"deny"`, or `"confirm"`.                                                    |
| `tool_permissions.tools`               | `{}`                                            | Per-tool permissions and input-matching rules.                                                                    |
| `default_profile`                      | `"write"`                                       | Default Zed Agent profile.                                                                                        |
| `profiles`                             | Built-in `write`, `ask`, and `minimal` profiles | Named profiles controlling models and available tools.                                                            |
| `single_file_review`                   | `false`                                         | Show edit-review controls in individual files as well as the review multibuffer.                                  |
| `auto_compact.enabled`                 | `true`                                          | Summarize earlier messages automatically at the configured context threshold.                                     |
| `auto_compact.threshold`               | `"90%"`                                         | Percentage of context capacity, positive tokens-used count, or negative tokens-remaining count.                   |
| `enable_feedback`                      | `true`                                          | Show feedback controls where supported and permitted by organization policy.                                      |
| `inline_assistant_use_streaming_tools` | `true`                                          | Use streaming tools for inline assists when supported by the selected model.                                      |
| `commit_message_include_project_rules` | `true`                                          | Include project instruction files when generating Git commit messages.                                            |
| `notify_when_agent_waiting`            | `"primary_screen"`                              | Notification display: `"primary_screen"`, `"all_screens"`, or `"never"`.                                          |
| `play_sound_when_agent_done`           | `"never"`                                       | Completion and input-required sounds: `"never"`, `"when_hidden"`, or `"always"`.                                  |
| `expand_edit_card`                     | `true`                                          | Expand new edit cards to show diffs.                                                                              |
| `expand_terminal_card`                 | `true`                                          | Expand new terminal cards to show output.                                                                         |
| `terminal_init_command`                | `""`                                            | Command run when creating or recreating a Terminal Thread shell, or an empty string to disable.                   |
| `terminal_output_limit_bytes`          | `16384`                                         | Maximum bytes of terminal tool command output sent to the agent; `head_lines` or `tail_lines` bypasses the limit. |
| `thinking_display`                     | `"auto"`                                        | Thinking-block presentation: `"auto"`, `"preview"`, `"always_expanded"`, or `"always_collapsed"`.                 |
| `cancel_generation_on_terminal_stop`   | `true`                                          | Cancel generation when clicking the terminal tool's Stop button.                                                  |
| `use_modifier_to_send`                 | `false`                                         | Require the platform's primary modifier with Enter to send messages.                                              |
| `message_editor_min_lines`             | `4`                                             | Minimum message-editor height in lines.                                                                           |
| `show_turn_stats`                      | `false`                                         | Show generation time and completed-turn duration.                                                                 |
| `show_merge_conflict_indicator`        | `true`                                          | Show the status-bar merge-conflict indicator for agent-assisted resolution.                                       |

Several of these settings have their own documentation with complete examples: [Model Temperature](../ai/agent-settings.md#model-temperature), [Automatic Compaction](../ai/agent-settings.md#automatic-compaction), [Agent Profiles](../ai/agent-profiles.md#settings), [Tool Permissions](../ai/tool-permissions.md#configuration), [Notifications](../ai/agent-panel.md#get-notified), and [Terminal Thread Initialization](../ai/terminal-threads.md#terminal-thread-init-command).

### Prevent Idle Sleep

- Description: Whether to keep the system from idle-sleeping while an agent thread is running. See [Keeping the System Awake](../ai/agent-panel.md#prevent-idle-sleep).
- Setting: `agent.prevent_idle_sleep`
- Default: `true`

**Options**

`boolean` values

### Subagent Model {#agent-subagent-model}

- Description: The model, reasoning, and speed settings for new Zed Agent subagents. This setting does not configure external agents. See [Subagent Models](../ai/agent-settings.md#subagent-models).
- Setting: `agent.subagent_model`

## Context Servers {#context-servers}

- Description: Model Context Protocol (MCP) servers available to the agent, keyed by server ID.
- Setting: `context_servers`
- Default: `{}`

Adding a server from **Settings → AI → MCP Servers** writes an entry here.
Local servers use `command`, `args`, and `env`; remote servers use `url` and optional `headers`:

```json [settings]
{
  "context_servers": {
    "local-mcp-server": {
      "command": "some-command",
      "args": ["arg-1", "arg-2"],
      "env": {}
    },
    "remote-mcp-server": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

For servers installed from extensions, the configuration form Zed shows after installation stores the extension's options in the entry's `settings` object.
Any server can be turned off with `"enabled": false`.
The [MCP documentation](../ai/mcp.md#as-custom-servers) covers authentication and other options.

## Context Server Timeout {#context-server-timeout}

- Description: Default timeout for MCP requests, including tool calls, in seconds.
- Setting: `context_server_timeout`
- Default: `60`

Stdio and HTTP servers can override this with their own `timeout`.
Timeouts are capped at `600` seconds.

## Agent Servers {#agent-servers}

- Description: [External agents](../ai/external-agents.md) available in the Agent Panel, keyed by agent ID.
- Setting: `agent_servers`
- Default: `{}`

Adding a custom agent from the **External Agents** page in Agent Settings writes an entry here.
A custom agent runs a command that speaks the Agent Client Protocol (ACP):

```json [settings]
{
  "agent_servers": {
    "my-agent": {
      "type": "custom",
      "command": "node",
      "args": ["~/projects/agent/index.js", "--acp"],
      "env": {}
    }
  }
}
```

Agents installed from the ACP Registry use `"type": "registry"` and accept only `env` overrides in place of `command` and `args`.
Both types also accept:

- `default_mode`: Mode that new threads start in, for agents that support modes.
- `default_config_options`: Default values for the agent's session options, keyed by option ID.
- `favorite_config_option_values`: Favorited values for the agent's session options, keyed by option ID.

## Collaboration Panel

- Description: Customizations for the collaboration panel.
- Setting: `collaboration_panel`
- Default:

```json [settings]
{
  "collaboration_panel": {
    "button": true,
    "dock": "right",
    "default_width": 240
  }
}
```

**Options**

- `button`: Whether to show the collaboration panel button in the status bar
- `dock`: Where to dock the collaboration panel. Can be `left` or `right`
- `default_width`: Default width of the collaboration panel

## Debuggers {#debuggers}

- Description: Preferred debug adapters for automatically generated debug scenarios.
- Setting: `debuggers`
- Default: `[]`

Use a list of adapter names, usually within `languages.<Language>`.
Zed uses the first listed adapter.
With an empty list, Zed falls back to the language's preferred adapter.
See [Automatic Scenario Creation](../debugger.md#automatic-scenario-creation).

## Debug Adapter Configuration {#debug-adapter-configuration}

- Description: Override debug-adapter launch commands, arguments, and environment variables by adapter name.
- Setting: `dap`
- Default:

```json [settings]
{
  "dap": {
    "CodeLLDB": {
      "env": {
        "RUST_LOG": "info"
      }
    }
  }
}
```

Each adapter accepts optional `binary`, `args`, and `env` fields to customize how Zed launches it, as described in [Customizing Debug Adapters](../debugger.md#customizing-debug-adapters).

## Debugger

- Description: Configuration for debugger panel and settings
- Setting: `debugger`
- Default:

```json [settings]
{
  "debugger": {
    "stepping_granularity": "line",
    "save_breakpoints": true,
    "timeout": 2000,
    "log_dap_communications": true,
    "format_dap_log_messages": true,
    "dock": "bottom",
    "button": true
  }
}
```

**Options**

- `timeout`: Timeout for establishing a TCP connection to a debug adapter, in milliseconds.
- `log_dap_communications`: Whether to log messages between Zed and active debug adapters.
- `format_dap_log_messages`: Whether to format messages in the debug-adapter log.

See the [debugger page](../debugger.md) for more information about debugging support within Zed.

## Git Panel

- Description: Setting to customize the behavior of the git panel.
- Setting: `git_panel`
- Default:

```json [settings]
{
  "git_panel": {
    "button": true,
    "dock": "right",
    "default_width": 360,
    "status_style": "icon",
    "file_icons": false,
    "folder_indicator": "icon",
    "fallback_branch_name": "main",
    "sort_by": "path",
    "group_by": "status",
    "collapse_untracked_diff": false,
    "tree_view": false,
    "scrollbar": {
      "show": null
    },
    "starts_open": false,
    "show_count_badge": false,
    "diff_stats": true,
    "commit_title_max_length": 0,
    "entry_primary_click_action": "project_diff",
    "commit_editor": "expanded"
  }
}
```

**Options**

- `button`: Whether to show the git panel button in the status bar
- `dock`: Where to dock the git panel. Can be `left` or `right`
- `default_width`: Default width of the git panel
- `status_style`: How to display git status. Can be `label_color` or `icon`
- `file_icons`: Whether to show file icons in the git panel
- `folder_indicator`: What to show for directories in the git panel. Can be `icon`, `chevron`, or `both`
- `fallback_branch_name`: What branch name to use if `init.defaultBranch` is not set
- `sort_by`: How to sort entries in the git panel. Can be `path` or `name`
- `group_by`: How to group entries in the git panel. Can be `none` or `status`
- `collapse_untracked_diff`: Whether to collapse untracked files in the diff panel
- `tree_view`: Whether to show entries in tree or flat view in the panel
- `scrollbar`: When to show the scrollbar in the git panel
- `starts_open`: Whether the git panel should open on startup
- `commit_editor`: Whether the commit message editor is shown in the git panel by default. Can be `expanded` or `collapsed`
- `show_count_badge`: Whether to show a badge on the git panel icon with the count of uncommitted changes
- `diff_stats`: Whether to show the addition/deletion change count next to each file in the git panel
- `commit_title_max_length`: Maximum length of the commit message title before a warning is shown. Set to `0` to disable
- `entry_primary_click_action`: Default action when clicking a changed file in the git panel. Can be `project_diff`, `file_diff`, or `view_file`

## Git Worktree Directory

- Description: Directory where git worktrees are created, relative to the repository working directory.
- Setting: `git.worktree_directory`
- Default: `"../worktrees"`

When the resolved directory falls outside the project root, the project's directory name is automatically appended so that sibling repos don't collide. For example, with the default `"../worktrees"` and a project at `~/code/zed`, worktrees are created under `~/code/worktrees/zed/`.

When the resolved directory is inside the project root, no extra component is added (it's already project-scoped).

**Examples**:

- `"../worktrees"` — `~/code/worktrees/<project>/` (default)
- `".git/zed-worktrees"` — `<project>/.git/zed-worktrees/`
- `"my-worktrees"` — `<project>/my-worktrees/`

Trailing slashes are ignored.

```json [settings]
{
  "git": {
    "worktree_directory": "../worktrees"
  }
}
```

## Git Hosting Providers

- Description: Register self-hosted GitHub, GitLab, or Bitbucket instances so commit hashes, issue references, and permalinks resolve to the right host.
- Setting: `git_hosting_providers`
- Default: `[]`

**Options**

Each entry accepts:

- `provider`: One of `github`, `gitlab`, or `bitbucket`
- `name`: Display name for the instance
- `base_url`: Base URL, e.g. `https://git.example.corp`

You can define these in user or project settings; project settings are merged on top of user settings.

```json [settings]
{
  "git_hosting_providers": [
    {
      "provider": "github",
      "name": "BigCorp GitHub",
      "base_url": "https://git.example.corp"
    }
  ]
}
```

## Outline Panel

- Description: Customize outline panel
- Setting: `outline_panel`
- Default:

```json [settings]
{
  "outline_panel": {
    "button": true,
    "default_width": 300,
    "dock": "right",
    "file_icons": true,
    "folder_indicator": "icon",
    "git_status": true,
    "indent_size": 20,
    "auto_reveal_entries": true,
    "auto_fold_dirs": true,
    "indent_guides": {
      "show": "always"
    },
    "scrollbar": {
      "show": null
    },
    "multi_buffer_hide_symbols": false,
    "expand_outlines_with_depth": 100
  }
}
```

**Options**

- `expand_outlines_with_depth`: Collapse outline items with children at this depth or deeper; `0` collapses all of them.

## Calls

- Description: Customize behavior when participating in a call
- Setting: `calls`
- Default:

```json [settings]
{
  "calls": {
    // Join calls with the microphone live by default
    "mute_on_join": false,
    // Share your project when you are the first to join a channel
    "share_on_join": false
  }
}
```

## Colorize Brackets

- Description: Whether to use tree-sitter bracket queries to detect and colorize the brackets in the editor (also known as "rainbow brackets").
- Setting: `colorize_brackets`
- Default: `false`

**Options**

`boolean` values

The colors that are used for different indentation levels are defined in the theme (theme key: `accents`). They can be customized by using theme overrides.

## Unnecessary Code Fade

- Description: How much to fade out unused code.
- Setting: `unnecessary_code_fade`
- Default: `0.3`

**Options**

Float values between `0.0` and `0.9`, where:

- `0.0` means no fading (unused code looks the same as used code)
- `0.9` means maximum fading (unused code is very faint but still visible)

**Example**

```json [settings]
{
  "unnecessary_code_fade": 0.5
}
```

## UI Font Family

- Description: The name of the font to use for text in the UI.
- Setting: `ui_font_family`
- Default: `.ZedSans`. This currently aliases to [IBM Plex](https://www.ibm.com/plex/).

**Options**

The name of any font family installed on the system, `".ZedSans"` to use the Zed-provided default, or `".SystemUIFont"` to use the system's default UI font (on macOS and Windows).

## UI Font Features

- Description: The OpenType features to enable for text in the UI.
- Setting: `ui_font_features`
- Default:

```json [settings]
{
  "ui_font_features": {
    "calt": false
  }
}
```

- Platform: macOS and Windows.

**Options**

Zed supports all OpenType features that can be enabled or disabled for a given UI font, as well as setting values for font features.

For example, to disable font ligatures, add the following to your settings:

```json [settings]
{
  "ui_font_features": {
    "calt": false
  }
}
```

You can also set other OpenType features, like setting `cv01` to `7`:

```json [settings]
{
  "ui_font_features": {
    "cv01": 7
  }
}
```

## UI Font Fallbacks

- Description: The font fallbacks to use for text in the UI.
- Setting: `ui_font_fallbacks`
- Default: `null`
- Platform: macOS and Windows.

**Options**

For example, to use `Nerd Font` as a fallback, add the following to your settings:

```json [settings]
{
  "ui_font_fallbacks": ["Nerd Font"]
}
```

## UI Font Size

- Description: The default font size for text in the UI.
- Setting: `ui_font_size`
- Default: `16`

**Options**

`integer` values from `6` to `100` pixels (inclusive)

## UI Font Weight

- Description: The default font weight for text in the UI.
- Setting: `ui_font_weight`
- Default: `400`

**Options**

`integer` values between `100` and `900`

## Settings Profiles

- Description: Configure any number of settings profiles that are temporarily applied when selected from {#action settings_profile_selector::Toggle}.
- Setting: `profiles`
- Default: `{}`

In your `settings.json` file, add the `profiles` object.
Each key within this object is the name of a settings profile. Each profile has an optional `base` field (`"user"` or `"default"`) and a `settings` object containing any of Zed's settings.

Example:

```json [settings]
{
  "profiles": {
    "Presenting (Dark)": {
      "settings": {
        "agent_buffer_font_size": 18.0,
        "buffer_font_size": 18.0,
        "theme": "One Dark",
        "ui_font_size": 18.0
      }
    },
    "Presenting (Light)": {
      "settings": {
        "agent_buffer_font_size": 18.0,
        "buffer_font_size": 18.0,
        "theme": "One Light",
        "ui_font_size": 18.0
      }
    },
    "Writing": {
      "settings": {
        "agent_buffer_font_size": 15.0,
        "buffer_font_size": 15.0,
        "theme": "Catppuccin Frappé - No Italics",
        "ui_font_size": 15.0,
        "tab_bar": { "show": false },
        "toolbar": { "breadcrumbs": false }
      }
    }
  }
}
```

To preview and enable a settings profile, open the command palette via {#kb command_palette::Toggle} and search for {#action settings_profile_selector::Toggle}.

## Platform and Release-Channel Overrides {#platform-and-release-channel-overrides}

Apply settings only on a specific operating system or release channel by nesting them under these keys in your user settings:

- `stable` or `preview`: applies only to that release channel.
- `linux`, `macos`, or `windows`: applies only to that operating system.

When the same setting is set in several places, Zed applies them in this order, with later layers taking precedence:

1. Top-level user settings
2. The block for the current release channel
3. The block for the current operating system

For example, this uses One Light on Preview and disables middle-click paste on Linux:

```json [settings]
{
  "preview": {
    "theme": "One Light"
  },
  "linux": {
    "middle_click_paste": false
  }
}
```

The [Per-Release Channel Overrides](../configuring-zed.md#per-release-channel-overrides) section has a longer example.

## An example configuration:

```json [settings]
// ~/.config/zed/settings.json
{
  "theme": "cave-light",
  "tab_size": 2,
  "preferred_line_length": 80,
  "soft_wrap": "none",

  "buffer_font_size": 18,
  "buffer_font_family": ".ZedMono",

  "autosave": "on_focus_change",
  "format_on_save": "off",
  "vim_mode": false,
  "terminal": {
    "font_family": "FiraCode Nerd Font Mono",
    "blinking": "off"
  },
  "languages": {
    "C": {
      "format_on_save": "on",
      "formatter": "language_server",
      "preferred_line_length": 64,
      "soft_wrap": "bounded"
    }
  }
}
```
