---
title: Helm
description: "Configure Helm language support in Zed, including language servers, formatting, and debugging."
---

# Helm

Support for Helm in Zed is provided by the community-maintained [Helm extension](https://github.com/cabrinha/helm.zed).

- Tree-sitter: [tree-sitter-go-template](https://github.com/ngalaiko/tree-sitter-go-template/tree/master)
- Language Server: [mrjosh/helm-ls](https://github.com/mrjosh/helm-ls)

## Setup

Install the Helm extension. Zed then uses the Helm language for these files:

- `.tpl`, `.yaml` and `.yml` files inside a `templates` directory
- `.yaml` and `.yml` files inside a `helmfile.d` directory

Because helm-ls also supports values files, you can mark them as Helm by adding this to your `.zed/settings.json`:

```json [settings]
  "file_types": {
    "Helm": ["**/values*.yaml"]
  }
```
