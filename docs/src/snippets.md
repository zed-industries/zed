---
title: Snippets - Zed
description: Create and use code snippets in Zed with tab stops, placeholders, variables, and language-scoped triggers.
---

# Snippets

Use the {#action snippets::ConfigureSnippets} action to create a new snippets file or edit an existing snippets file for a specified [scope](#scopes).

The snippets are located in `~/.config/zed/snippets` directory to which you can navigate with the {#action snippets::OpenFolder} action.

## Example configuration

```json
{
  // Each snippet must have a name and body, but the prefix and description are optional.
  // The prefix is used to trigger the snippet, but when omitted then the name is used.
  // Use placeholders like $1, $2 or ${1:defaultValue} to define tab stops.
  // The $0 determines the final cursor position.
  // Placeholders with the same value are linked.
  // If the snippet contains the $ symbol outside of a placeholder, it must be escaped with two slashes (e.g. \\$var).
  "Log to console": {
    "prefix": "log",
    "body": ["console.info(\"Hello, ${1:World}!\")", "$0"],
    "description": "Logs to console"
  }
}
```

## Variables

Snippet bodies can reference variables with `$NAME` or `${NAME}`, and give them a default with `${NAME:default}`. The default is used when the variable has no value (for example, `TM_SELECTED_TEXT` when nothing is selected). A variable Zed doesn't recognize becomes an editable placeholder showing the variable's name, so a typo stays visible and fixable instead of disappearing.

Variables prefixed with `TM_` originate from [TextMate](https://macromates.com/manual/en/environment_variables), the editor that introduced this snippet syntax. Sublime Text and VS Code later adopted the same `TM_` variables and syntax, so snippets written for those editors can be reused in Zed with little to no changes.

```json
{
  "Log selection": {
    "prefix": "logsel",
    "body": "console.info(\"${TM_SELECTED_TEXT:value}\");$0",
    "description": "Logs the current selection"
  }
}
```

| Variable                   | Value                                              |
| -------------------------- | --------------------------------------------------- |
| `TM_SELECTED_TEXT`         | The currently selected text                          |
| `TM_CURRENT_LINE`          | The text of the line containing the cursor           |
| `TM_CURRENT_WORD`          | The word under the cursor                            |
| `TM_LINE_INDEX`            | The 0-based line number of the cursor                |
| `TM_LINE_NUMBER`           | The 1-based line number of the cursor                |
| `TM_FILENAME`              | The file name, including its extension               |
| `TM_FILENAME_BASE`         | The file name, without its extension                 |
| `TM_DIRECTORY`             | The directory containing the file                    |
| `TM_FILEPATH`              | The absolute path of the file                        |
| `RELATIVE_FILEPATH`        | The path of the file, relative to the project        |
| `CLIPBOARD`                | The current clipboard contents                       |
| `CURRENT_YEAR`             | The current year, e.g. `2026`                        |
| `CURRENT_YEAR_SHORT`       | The current two-digit year, e.g. `26`                |
| `CURRENT_MONTH`            | The current month, zero-padded, e.g. `03`            |
| `CURRENT_MONTH_NAME`       | The current month's full name, e.g. `March`          |
| `CURRENT_MONTH_NAME_SHORT` | The current month's abbreviated name, e.g. `Mar`     |
| `CURRENT_DATE`             | The current day of the month, zero-padded            |
| `CURRENT_DAY_NAME`         | The current day's full name, e.g. `Tuesday`          |
| `CURRENT_DAY_NAME_SHORT`   | The current day's abbreviated name, e.g. `Tue`       |
| `CURRENT_HOUR`             | The current hour, 24-hour clock, zero-padded         |
| `CURRENT_MINUTE`           | The current minute, zero-padded                      |
| `CURRENT_SECOND`           | The current second, zero-padded                      |
| `CURRENT_SECONDS_UNIX`     | The number of seconds since the Unix epoch           |
| `CURRENT_TIMEZONE_OFFSET`  | The current UTC offset, e.g. `+02:00`                |
| `RANDOM`                   | 6 random base-10 digits                              |
| `RANDOM_HEX`               | 6 random base-16 digits                              |
| `UUID`                     | A version 4 UUID                                     |

Variables that depend on the cursor or buffer (like `TM_SELECTED_TEXT` or `TM_FILENAME`) are resolved relative to the primary cursor. With multiple cursors, the same resolved value is inserted at every cursor.

## Scopes

The scope is determined by the language name in lowercase e.g. `python.json` for Python, `shell script.json` for Shell Script, but there are some exceptions to this rule:

| Scope      | Filename        |
| ---------- | --------------- |
| Global     | snippets.json   |
| JSX        | javascript.json |
| Plain Text | plaintext.json  |

To create JSX snippets you have to use `javascript.json` snippets file, instead of `jsx.json`, but this does not apply to TSX and TypeScript which follow the above rule.

Path separators (`/` and `\`) are removed from the file name, so a language named `PL/X` uses `plx.json`.

## Known Limitations

- Only the first prefix is used when a list of prefixes is passed in.
- Currently only the `json` snippet file format is supported.
