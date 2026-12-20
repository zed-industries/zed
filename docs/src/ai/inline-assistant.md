---
title: Moving from the Inline Assistant - Zed
description: Use editor and terminal selections as context in the Agent Panel.
---

# Moving from the Inline Assistant

Zed has removed the Inline Assistant. To ask about selected code or terminal output, select the text and run {#action agent::AddSelectionToThread}. In the [Agent Panel](./agent-panel.md), describe the change you want or ask a question about the selection.

To keep your shortcut, replace its entire value in `keymap.json` with `"agent::AddSelectionToThread"`. If the old value included a prompt, such as `["assistant::InlineAssist", { "prompt": "Explain this code" }]`, enter that prompt in the Agent Panel after using the shortcut.
