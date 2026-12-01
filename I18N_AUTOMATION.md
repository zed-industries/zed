# Zed i18n 自动同步与构建

本仓库通过 `i18n` 分支维护中文界面改动，并借助 GitHub Actions 自动跟随上游更新、编译、发布二进制。

## 分支结构

- `main`：初始 fork 基线，含最初的 i18n 提交（历史用途，不再更新）
- `i18n`：**工作分支**，自动合并上游并编译。所有 i18n 改动都在这里
- `upstream/main`：指向 `zed-industries/zed`，只读跟踪源

相对上游，`i18n` 分支只多出 11 个文件的差异（i18n crate、翻译表、三处接入点）。

## 自动化流程

`.github/workflows/i18n-auto-build.yml` 定义流程：

1. 检出 `i18n` 分支
2. 拉取上游 `zed-industries/zed` 的 main
3. 用 `i18n_sync.py` 合并：先 `git merge -X theirs` 接受上游，再**幂等重放**所有 i18n 注入点（Cargo.toml、main.rs、设置 UI、翻译表等），并生成 Markdown 检查报告
4. 安装系统依赖与 Rust 工具链
5. 下载并缓存 WebRTC 预编译库（125MB，避免重复下载）
6. `cargo build --release --package zed --bin zed`
7. 推送同步后的 `i18n` 分支
8. 打包二进制并发布为 GitHub Release 资产
9. **发送邮件反馈**（成功或失败都发），含同步检查明细、编译结果、Release 链接与运行日志地址

触发方式：

- 定时：每天 UTC 03:00（北京时间 11:00）
- 手动：GitHub 仓库 Actions 页面 → `i18n auto sync and build` → Run workflow

## 首次启用检查项

1. **启用 Actions**：仓库 Settings → Actions → General → Workflow permissions，选择「Read and write permissions」，否则 `GITHUB_TOKEN` 无法推送分支和创建 Release。
2. **确认 workflow 文件在 i18n 分支**：`.github/workflows/i18n-auto-build.yml` 已随提交推送到 `i18n` 分支。
3. **WebRTC 下载**：Actions 的 Ubuntu runner 网络通常可直接下载 GitHub Release；若失败，`LK_CUSTOM_WEBRTC` 逻辑仍可用，需自行缓存 `/opt/webrtc`。
4. **配置邮件 SMTP**：在仓库 Settings → Secrets and variables → Actions 添加以下 Secret，否则邮件步骤会跳过发送（不影响构建）：

   | Secret | 说明 | 示例 |
   |---|---|---|
   | `SMTP_HOST` | SMTP 服务器 | `smtp.gmail.com` |
   | `SMTP_PORT` | 端口（TLS） | `587` |
   | `SMTP_USER` | 发件邮箱 | `bot@example.com` |
   | `SMTP_PASSWORD` | 邮箱授权码（非登录密码） | `xxxx xxxx xxxx xxxx` |
   | `MAIL_TO` | 收件邮箱 | `you@example.com` |

## 本地手动同步

在已配置 upstream 的克隆中：

```bash
git checkout i18n
python3 i18n_sync.py --ref main --report /tmp/i18n-report.md
```

脚本会：
- 拉取上游并以 `-X theirs` 合并（冲突时一律取上游）
- 幂等重放所有 i18n 注入点：每个点检查"已存在则跳过，缺失则按锚点插入"
- `gpui_shared_string.rs` 若被上游重写导致翻译丢失，从 `i18n-patches/` 的备份恢复
- 检查 `Cargo.lock` 中 zed_i18n 是否注册
- 生成 Markdown 检查报告（`--report` 指定路径）
- 无错误时自动提交；有错误时以退出码 1 结束并列出问题

这种"接受上游 + 脚本重放"的方式，彻底避免了 `Cargo.toml`、`main.rs` 等高频变动文件的合并冲突。

## 冲突处理

- **Cargo.lock 冲突**：自动解决（上游依赖版本为准 + 重新注册 zed_i18n）
- **代码文件冲突**：需人工介入。通常是上游改动了 `SharedString` 的 `From` 实现、`main.rs` 启动段，或 `Cargo.toml` 的 members/dependencies 段。解决后提交即可。

## 语言设置

编译产物默认英文。切换语言有三种方式：

1. **图形界面**：Settings → General → General Settings → **Interface Language**，下拉选择 English / Chinese Simplified / Chinese Traditional / Japanese。**重启后生效**。
2. 环境变量：`ZED_I18N_LANG=zh-CN`（优先级高于设置文件）
3. 设置文件：`~/.config/zed/settings.json` 中加入 `"ui_language": "chinese_simplified"`（值来自 `UiLanguage` enum 的 snake_case 序列化）

UI 下拉选项由 `UiLanguage` enum（`crates/settings_content/src/ui_language.rs`）驱动，注册在 General 设置页。语言在启动时初始化一次，修改后需重启 Zed；已创建的 `SharedString` 不会自动重译。

翻译表位于 `crates/zed_i18n/locales/`，新增语言需：添加 JSON 文件 → 在 `zed_i18n.rs` 的 `LOCALES` 与 `include_str!` 分支注册 → 在 `UiLanguage` enum 加变体及其 `locale()` 映射 → 在 `normalize()` 加对应的 snake_case 别名。
