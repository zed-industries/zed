---
title: Terminal Threads - Zed
description: Run agent CLIs and TUIs directly in terminal-backed threads in Zed.
---

# Terminal Threads

Terminal Threads are terminal-backed threads in the [Threads Sidebar](./parallel-agents.md#threads-sidebar). Use them when you want to run an agent CLI or TUI directly in Zed.

Terminal Threads are different from [External Agents](./external-agents.md). External Agents integrate with Zed through ACP and render as agent threads. Terminal Threads run the native command-line tool in a terminal that Zed organizes as a thread.

## What Zed Owns {#what-zed-owns}

Zed owns the thread surface:

- the terminal-backed thread in the Threads Sidebar
- thread grouping by project
- switching and organizing the terminal session alongside other threads

## What the CLI Owns {#what-the-cli-owns}

The CLI or TUI running inside the terminal owns its own:

- authentication
- model/provider configuration
- subscriptions or API keys
- tool configuration
- skills and instruction files
- MCP configuration

[Zed Agent profiles](./agent-profiles.md), Zed Agent tool permissions, Zed Skills, and Zed Agent MCP settings do not automatically apply to Terminal Threads.

## Opening a Terminal Thread {#opening-a-terminal-thread}

Open the new-thread menu from the [Agent Panel](./agent-panel.md) using the agent selector button on the left or the `+` icon in the top-right of the panel toolbar, then choose **Terminal**. The Terminal Thread opens in the panel body, just like switching to an agent thread.

You can open as many Terminal Threads as you like. Each gets its own entry in the Threads Sidebar.

## Running a Command Automatically {#terminal-thread-init-command}

If you always run the same CLI in Terminal Threads, set the `agent.terminal_init_command` setting to have Zed run a command automatically whenever Zed creates a Terminal Thread shell:

```json [settings]
{
  "agent": {
    "terminal_init_command": "claude"
  }
}
```

The command is sent to the shell as if you had typed it, so it is interpreted by your configured shell—including on Windows and in remote or WSL projects—and the terminal remains a regular interactive shell after the command exits. It runs when creating a new Terminal Thread and when recreating a saved Terminal Thread after reopening a project.

You can also configure this from the Settings UI under **AI**, via the "Terminal Thread Init Command" field.

## Terminal Thread Titles {#terminal-thread-titles}

The terminal title in the toolbar updates automatically to reflect the running shell or process. You can set a custom name by clicking the title or the pencil icon that appears on hover. In the Threads Sidebar, right-click a Terminal Thread and select **Rename Title**, or select it and press {#kb agent::RenameSelectedThread}.

To edit the title of the active Terminal Thread from the Agent Panel, custom-map {#action agent::RenameSelectedThread} in your `keymap.json`. Its default binding is scoped to the Threads Sidebar.

## Notifications {#terminal-thread-notifications}

When a terminal produces a bell character while not in focus, Zed notifies you the same way it does when an agent finishes: with an operating system notification and an optional sound. Clicking the notification brings the terminal into focus and clears the indicator.

The same `agent.notify_when_agent_waiting` and `agent.play_sound_when_agent_done` settings apply.

## Closing Terminal Threads {#closing-terminal-threads}

Unlike agent threads, Terminal Threads are closed rather than archived. They do not go to Thread History. To close one, hover over it in the Threads Sidebar and click the **×** button, or select it and press {#kb agent::ArchiveSelectedThread}.

## CLI/TUI Setup Notes {#cli-setup}

Some agent CLIs and TUIs can send terminal signals, such as bell notifications or title updates, that Zed uses to show useful context in the sidebar.

### Claude Code Notifications {#claude-code-notifications}

Claude Code can notify you when it finishes a task or pauses for permission. To enable this, set `preferredNotifChannel` to `"terminal_bell"` in your Claude Code user settings:

```json
{
  "preferredNotifChannel": "terminal_bell"
}
```

You can also set this from within Claude Code by running `/config`, selecting `Local Notifications`, and choosing `Terminal Bell`.

> If you run Claude Code inside tmux, bell notifications may not reach the outer terminal unless passthrough is enabled. Add this to `~/.tmux.conf`:
>
> ```
> set -g allow-passthrough on
> ```

For more, see the [Claude Code documentation](https://code.claude.com/docs/en/terminal-config).

### Amp Notifications {#amp-notifications}

Amp updates terminal titles automatically and can also notify you when it needs your attention. To enable notifications in Zed Terminal Threads, add `AMP_FORCE_BEL=1` to your terminal environment settings:

```json [settings]
{
  "terminal": {
    "env": {
      "AMP_FORCE_BEL": "1"
    }
  }
}
```

Restart Amp after adding the environment variable.

### OpenCode Notifications {#opencode-notifications}

OpenCode can update terminal titles automatically. For Zed notifications, add an OpenCode plugin that emits a terminal bell when OpenCode needs your attention.

#### OpenCode V2

Create `.opencode/plugins/zed-bell/tui.js` in your project, or `~/.config/opencode/plugins/zed-bell/tui.js` to use it globally:

```js
import { readFileSync, writeSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { Plugin } from "@opencode/plugin/tui";
import { createEffect, on } from "solid-js";

const bell = () => writeSync(1, "\x07");
const readJson = (read) => {
  try {
    return JSON.parse(read());
  } catch {
    return undefined;
  }
};

// The plugin API does not expose the effective permission mode.
function autoaccept() {
  if (process.argv.includes("--auto")) return true;
  const config = process.env.XDG_CONFIG_HOME || join(homedir(), ".config");
  const mode =
    readJson(() => process.env.OPENCODE_CLI_CONFIG_CONTENT)?.session
      ?.permissions ??
    readJson(() => readFileSync(join(config, "opencode", "cli.json"), "utf8"))
      ?.session?.permissions;
  return mode === "autoaccept";
}

export default Plugin.define({
  id: "zed-bell",
  setup(context) {
    if (process.env.OPENCODE_CLIENT === "acp") return;

    const { session } = context.data;
    const [visited, setVisited] = context.storage.memory("sessions", {
      initial: {},
    });
    const current = () => {
      const route = context.ui.router.current();
      return route.type === "session"
        ? session.root(route.sessionID)
        : undefined;
    };
    const stopTracking = context.ui.slot({
      append: "app",
      render: () => {
        createEffect(
          on(
            current,
            (id) =>
              id &&
              setVisited((draft) => {
                draft[id] = true;
              }),
          ),
        );
        return null;
      },
    });
    // Tabs are shared between terminals, so only ring for sessions visited here.
    const belongsHere = (id) =>
      id === current() ||
      (visited[id] &&
        context.ui.tabs.enabled() &&
        context.ui.tabs.list().some((tab) => tab.sessionID === id));
    // A parent's execution can end while its subagents are still working.
    const busy = (id) =>
      [id, ...session.family(id)].some(
        (member) =>
          session.status(member) === "running" ||
          session.pending
            .list(member)
            .some((item) => item.type !== "synthetic"),
      );

    const stops = [
      stopTracking,
      context.data.on("session.execution.succeeded", ({ data }) => {
        if (belongsHere(data.sessionID) && !busy(data.sessionID)) bell();
      }),
      context.data.on("permission.asked", ({ data }) => {
        if (!autoaccept() && belongsHere(session.root(data.sessionID))) bell();
      }),
      context.data.on("form.created", ({ data }) => {
        if (belongsHere(session.root(data.form.sessionID))) bell();
      }),
    ];
    return () => stops.forEach((stop) => stop());
  },
});
```

The plugin rings when a session completes, asks a question, or requests a permission. It rings for the current session and open background sessions you've visited in that terminal. If you visit the same session in two terminals, both ring. After closing a terminal, visit its background sessions again to enable their bells.

OpenCode's plugin API doesn't expose the permission mode, so the plugin reads `session.permissions` from your CLI settings, inline configuration, and the `--auto` flag. Permission requests don't ring in auto-approval mode.

OpenCode reloads plugins when configuration changes. If an existing terminal doesn't pick up the plugin, run `/reload`. See the [OpenCode plugin documentation](https://opencode.ai/docs/build/plugins) for more information.

#### OpenCode V1

Create `.opencode/plugins/zed-bell.js` in your project, or `~/.config/opencode/plugins/zed-bell.js` to use it globally:

```js
export const ZedBell = async () => {
  return {
    event: async ({ event }) => {
      if (process.env.OPENCODE_CLIENT === "acp") return;

      if (event.type === "session.idle" || event.type === "permission.asked") {
        process.stdout.write("\x07");
      }
    },
  };
};
```

Restart OpenCode after adding the plugin.

### Pi Notifications {#pi-notifications}

Pi can use an extension to emit a notification when it finishes a turn. Create `.pi/extensions/zed-bell.ts` in your project, or `~/.pi/agent/extensions/zed-bell.ts` to use it globally:

```ts
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  pi.on("agent_end", async () => {
    process.stdout.write("\x07");
  });
}
```

Restart Pi after adding the extension, or run `/reload` if the extension is in one of Pi's auto-discovered extension locations.

### Codex Terminal Titles {#codex-terminal-titles}

Codex can update the terminal title as it works, which Zed uses to show useful context for Codex Terminal Threads in the sidebar, such as the project, current status, branch, model, or task progress.

To configure this from within Codex, run `/title` and use the picker to choose which fields appear and in what order. Codex saves the selection to `tui.terminal_title` in `~/.codex/config.toml`. You can also edit it directly:

```toml
[tui]
terminal_title = ["spinner", "project-name", "run-state", "thread-title"]
```

## Credentials and Remote Projects {#credentials-and-remote-projects}

Credentials come from the terminal session and the CLI/TUI running inside it.

In remote projects, the CLI may read the remote shell environment and remote config files. In local Terminal Threads, it reads the local shell environment and local config files. Zed does not copy [API keys from LLM provider settings](./use-api-access.md) into Terminal Threads.

## When to Use Terminal Threads {#when-to-use-terminal-threads}

Use Terminal Threads when:

- you want the tool's native CLI/TUI experience
- no ACP integration exists
- you want subscription behavior owned by the CLI
- you want the CLI to use its own native config files

For ACP-integrated agents, see [External Agents](./external-agents.md).
