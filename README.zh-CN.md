# FasterVault

[English](README.md) · **简体中文**

FasterVault 是一个用 Rust 编写的命令行工具和本地服务，用于搜索 Obsidian 笔记和基于笔记提问。SQLite 保存索引时的笔记快照，Tantivy 提供关键词搜索，Qdrant Cloud 负责生成嵌入向量和向量检索。配置 DeepSeek 后即可使用问答功能。

## 功能

- 将 Markdown 切成片段，保留原文件路径和行号。
- 手动增量更新索引。更新中断后，可再次运行 `index` 修复。
- 支持中英文关键词搜索、语义搜索和混合检索。
- 用 Context 取得去重后的原文片段，并限制总字符数。
- 生成带来源引用的回答。默认直接检索后回答（Direct RAG），也可选用有步骤和时长上限的 Plan-Execute。
- 提供四个本地 MCP 工具，分别用于查看状态、搜索、获取原文片段和问答。

一个服务进程对应一个 Obsidian 库。索引靠手动命令更新，工具暂未提供文件监听和笔记编辑功能。Plan-Execute 处于实验阶段，本地回归测试已覆盖流程控制，真实模型的表现以及相对 Direct RAG 的收益仍待验证。

关键词搜索只使用本地数据。建索引和向量检索会把文本发给 Qdrant Cloud。Ask 会把问题和选中的原文片段发给 DeepSeek。通过 MCP 调用 `vault_context` 时，选中的原文也会返回给客户端。

## 安装（macOS）

先安装 [Rust/Cargo](https://rustup.rs) 和 Xcode Command Line Tools（`xcode-select --install`）。安装脚本适用于 macOS，还需要 Bash、curl，以及 `shasum` 或 `sha256sum`。CI 检查 macOS ARM64 的构建。使用时从源码编译即可。

```bash
git clone --branch dev https://github.com/dognoid132/FasterVault.git
cd FasterVault
./setup.sh
export PATH="$HOME/.local/bin:$PATH"
```

`setup.sh` 会编译并安装 `vault`、`vaultd` 和 `vault-mcp`，下载经过校验和验证的 tokenizer，并为缺失的配置文件生成模板。它会输出配置目录和启动 `vaultd` 的完整命令，后续配置和启动由你手动完成。需要长期使用时，可以把上面的 `export PATH` 加到 shell 配置中。

默认安装到 `~/.local`，配置放在 `${XDG_CONFIG_HOME:-$HOME/.config}/fastervault`。可以分别指定这两个目录。

```bash
./setup.sh --prefix /your/prefix --config-dir /your/config-directory
```

升级时，拉取最新代码后运行 `./setup.sh --replace`。这会替换已安装的程序和两份 README，保留配置、笔记和索引。检测到已安装的程序时，脚本要求显式传入 `--replace`。安装后可以移走源码目录。如果还要从源码升级，保留这份 checkout 更方便。

## 手动配置

启动前编辑生成的配置文件，默认位于 `~/.config/fastervault`。

- `vaultd.local.toml`：填写 Obsidian 库的绝对路径 `vault_path` 和本地数据目录 `data_dir`，并为本库指定专用的 Qdrant `collection`。默认监听 `127.0.0.1:7878`。
- `qdrant.local.toml`：填写 Qdrant Cloud 的 gRPC HTTPS endpoint 和 API key。`vaultd` 启动时需要连接 Qdrant。
- 问答（可选）：取消 `vaultd.local.toml` 中 `[llm]` 段的注释，填写 DeepSeek 模型名和 API key。仅使用搜索和 Context 时可以省略这一段。
- MCP（可选）：修改 `codex-mcp.example.toml` 中的 `vault-mcp` 绝对路径和 Obsidian 库路径，再按下文接入客户端。

安装脚本以 `0600` 权限创建私有配置，保留已有文件。把 `data_dir` 放在 Obsidian 库外。路径建议使用绝对路径，因为相对路径以启动目录为基准。已有数据需要手动迁移。

程序依次按 `FASTERVAULT_TOKENIZER`、`XDG_CACHE_HOME` 和默认缓存路径 `~/.cache/fastervault/<revision>/tokenizer.json` 查找 tokenizer。安装后保留该文件，`vaultd` 从本地加载。

如果只需编译，可以运行与 GitHub Actions 一样的命令。

```bash
./setup.sh --build-only
```

此模式只编译三个 release 程序。CI 用它检查构建，测试、模型调用、发布和上传二进制文件均在此流程之外。

## 启动与使用

使用安装脚本输出的配置路径。下面以默认目录为例，在一个终端启动 `vaultd`。

```bash
vaultd --config "$HOME/.config/fastervault/vaultd.local.toml" \
  --qdrant-config "$HOME/.config/fastervault/qdrant.local.toml"
```

在另一个终端运行以下命令。把示例中的库路径替换为配置中的 `vault_path`。

```bash
vault status
vault --vault /ABS/PATH/TO/VAULT index
vault --vault /ABS/PATH/TO/VAULT search "CancellationToken" --mode keyword
vault --vault /ABS/PATH/TO/VAULT search "how to stop a task" --mode hybrid
vault --vault /ABS/PATH/TO/VAULT context "how to stop a task" --limit 5 --max-chars 8000
vault --vault /ABS/PATH/TO/VAULT ask "how to stop a task"
vault --vault /ABS/PATH/TO/VAULT ask "compare two cancellation approaches" --strategy plan-execute
```

可以重复使用 `--files relative/note.md`，把查询限定到指定笔记。查询命令加 `--json` 可输出 JSON。支持 `--server` 的命令可以指定本机回环地址，默认为 `127.0.0.1:7878`。`search` 默认使用关键词检索，`context` 和 `ask` 默认使用混合检索。其他参数可用各命令的 `--help` 查看。

笔记修改或删除后，再运行一次 `index`。更新前，搜索仍基于上一次索引时保存的内容。如果更新中断，先重新运行 `index` 修复，查询才会恢复。更改切分规则后，使用新的 `data_dir` 和 Qdrant collection 重建索引。

## 接入 MCP

先手动启动 `vaultd`，然后用已安装的 `vault-mcp` 的绝对路径配置客户端。

```toml
[mcp_servers.fastervault]
command = "/ABS/PATH/TO/PREFIX/bin/vault-mcp"
args = ["--server", "127.0.0.1:7878", "--vault", "/ABS/PATH/TO/VAULT"]
tool_timeout_sec = 120
```

客户端通过 stdio 调用 `vault-mcp`，后者再把请求通过 HTTP 转给 `vaultd`。`vault_context` 返回给客户端可用的原文片段。`vault_ask` 还会调用服务端配置的 DeepSeek 模型来生成答案。`vault_ask` 的 `strategy` 默认是 `direct`，可设为 `plan_execute`。MCP 工具均为只读。

Codex 对项目配置的自动加载因版本而异。如果客户端找不到 MCP 服务，可查看[官方配置说明](https://developers.openai.com/codex/mcp)。CLI 和 MCP 适配器最多等待 Ask 105 秒，Plan-Execute 在服务端的总时限为 90 秒。客户端和服务端各自计时，单独调大模型超时只影响服务端的等待时间。取消客户端调用后，模型服务仍可能计费。
