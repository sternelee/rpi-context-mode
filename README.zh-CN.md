# rpi-context-mode

[English](README.md)

参考 [`pi-context-mode`](https://github.com/mczhoucn/pi-context-mode) 为 `rpi`
实现的上下文节省扩展：在临时沙箱中执行代码，把大输出、文档或网页索引到内置
SQLite FTS5 知识库，之后只检索需要的片段。

本扩展是原生 Rust `cdylib`，固定依赖 `rpi-plugin-sdk =0.31.0`，使用
`#![forbid(unsafe_code)]`，注册 11 个 `ctx_*` 工具和 `/context-mode` 命令。

## 安装

从源码目录安装：

```sh
rpi install --path .
```

从 GitHub Release 安装（发布 `rpi-context-mode-v<version>` 后）：

```sh
rpi install rpi-context-mode --github sternelee/rpi-context-mode
```

安装后重启或重载 rpi 会话。构建需要 Rust 1.88+；`rusqlite` 的 `bundled`
特性会编译内置 SQLite C 源码，因此构建机需要有 C 编译器。

## 工具列表

| 工具 | 作用 |
| --- | --- |
| `ctx_execute` | 在私有临时目录执行代码或 shell 命令，只把打印出的结果带入上下文。 |
| `ctx_execute_file` | 通过 `FILE_CONTENT` 处理工作区文件，不把文件内容整体读入上下文。 |
| `ctx_batch_execute` | 执行 1–16 条 shell 命令（可并发），索引全部输出，并在一次调用中回答 1–8 个查询。 |
| `ctx_index` | 将内联文本、单个文件或有界目录索引到 FTS5 知识库。 |
| `ctx_search` | 批量检索已索引内容，支持 source/contentType 过滤及 relevance/timeline 排序。 |
| `ctx_fetch_and_index` | 抓取 1–8 个 HTTP(S) URL 并索引，不返回原始页面。 |
| `ctx_stats` | 展示索引统计、存储路径、工具调用次数、字节数与上下文节省摘要。 |
| `ctx_doctor` | 诊断运行时可用性、FTS5、存储、shell 执行与安全模式。 |
| `ctx_upgrade` | 返回推荐的 rpi 升级命令，但不会实际执行或访问网络。 |
| `ctx_purge` | 永久删除指定来源或重置项目知识库（必须 `confirm: true`）。 |
| `ctx_insight` | 输出本地上下文节省报告；不打开浏览器、不访问网络。 |

宿主支持时，每个工具通过 `register_tool_prompt` 注册 `promptSnippet` 与
`promptGuidelines`，把工具选择指引放在工具元数据而不是系统提示词里。

### 上下文节省阈值

- `ctx_execute` / `ctx_execute_file`：
  - 输出超过 **5,000 字节** 且提供 `intent`：索引输出，只返回匹配的小节标题和
    预览（附可搜索词），完整内容用 `ctx_search` 查询；
  - 输出超过 **100 KiB** 且未提供 `intent`：索引输出并返回来源指针，不返回原文；
  - 更小的输出直接返回，并在前面附带执行的源码（`ctx_execute_file` 附带
    `path=...`）。
- `ctx_execute` 的源码回显最多 2,000 字符（只截断回显，完整代码仍进入沙箱）。
- `ctx_batch_execute` 总是把合并输出索引为 `batch:<labels>`，返回小节清单与查询
  匹配；`query_scope` 默认 `batch`。
- `ctx_search` 每个查询最多返回 2 条（`limit` 默认 2、最大 2），总输出上限 40 KiB。
- `ctx_index` 目录遍历默认扩展名 `.md .mdx .txt .json .yaml .yml .ts .tsx .js
  .jsx .py .rs .go .sh`，深度 5、最多 200 个文件、单文件 2 MiB、总计 16 MiB。

## 执行沙箱

`ctx_execute`、`ctx_execute_file`、`ctx_batch_execute` 以当前用户身份运行。
所谓“沙箱”是 `~/.rpi/context-mode/tmp/` 下的私有临时目录，外加：

- 清洗后的环境变量（移除 `BASH_ENV`、`ENV`、`NODE_OPTIONS`、`PYTHONSTARTUP`、
  `RUBYOPT`、`PERL5OPT`、`RUSTFLAGS`、`PHPRC`、.NET/CLR 注入变量等）；
- 单次调用超时（默认 30,000 ms，最大 600,000 ms；batch 默认 60,000 ms），超时
  终止整个进程组；
- 响应 rpi 工具生命周期的取消标志；
- stdout+stderr 合计 4 MiB 输出上限（超限终止进程）；
- 针对明显破坏性命令的拒绝规则（`rm -rf /`、`mkfs`、
  `dd if=/dev/zero of=/dev`、`shutdown` 等）。

它**不是**内核/容器沙箱，拥有当前用户的文件系统和网络权限。`background: true`
在超时后分离进程、返回部分输出，并记录 PID；插件关闭时终止进程并清理临时目录。

支持语言与运行时探测：`shell`、`python`、`javascript`、`typescript`、`ruby`、
`go`、`rust`（rustc 编译后运行）、`php`、`perl`、`r`、`elixir`、`csharp`
（`dotnet-script` 或 `dotnet script`）。缺少运行时会返回明确错误；可用
`ctx_doctor` 查看当前可用项。

`ctx_execute_file` 限制文件最大 512 KiB，并在代码前注入文件内容：JavaScript/TypeScript 为
`const FILE_CONTENT`，Python/Ruby/R 为 `FILE_CONTENT`，PHP/Perl 为
`$FILE_CONTENT`，Shell 为 `$FILE_CONTENT`，Elixir 为 `file_content`；文件不超过
8 KiB 时同时设置 `FILE_CONTENT` 环境变量（环境块有大小限制），Go/Rust 脚本可从
环境变量读取。包含 NUL 字节的文件会被拒绝。路径必须留在项目根目录内，并经过
敏感文件规则检查。

## 索引与检索

存储按项目隔离，路径使用规范化项目根目录的 SHA-256 前 16 位：

```text
~/.rpi/context-mode/projects/<16-hex>.db
```

环境变量：

| 变量 | 作用 |
| --- | --- |
| `RPI_CONTEXT_MODE_DIR` | 覆盖状态目录（默认 `~/.rpi/context-mode`）。 |
| `RPI_CONTEXT_MODE_DB` | 为所有项目指定明确的 SQLite 数据库路径。 |
| `RPI_CONTEXT_MODE_ALLOW_SENSITIVE` | 设为 `1`/`true`/`yes` 绕过内置敏感路径限制。 |
| `RPI_CONTEXT_MODE_STRICT_FETCH` | 设为 `1` 时额外阻止回环和 RFC1918 抓取目标。 |

Schema 使用 SQLite WAL、`busy_timeout = 5000`、触发器同步的 FTS5 表
（`tokenize='porter unicode61'`），另有抓取缓存表和指标表。

分块优先按 Markdown 标题切分（识别代码围栏），没有标题时对自然分段文本按空行
切分，超长小节再按行/空白边界拆到约 4 KiB。代码块（围栏或代码特征）标记为
`code`，其余为 `prose`。

`ctx_search` 使用 FTS5 `bm25(title, content)`：先 AND 查询，命中不足时重试 OR，
仍不足时回退到标识符子串匹配。结果包含标题、来源标签、内容类型和围绕匹配词的
片段；`sort: "timeline"` 按索引时间倒序。知识库为空时返回引导信息，提示先用
`ctx_batch_execute`、`ctx_fetch_and_index` 或 `ctx_index`。

目录索引跳过 `node_modules`、`.git`、`dist`、`build`、`.next`、`coverage`、
`.venv`、`__pycache__`、`target`、`.DS_Store`，并合并根目录 `.gitignore`
（忽略否定行）和显式 `exclude` glob。`include`/`exclude`/`.gitignore` 使用简单
`*`/`**`/`?` 匹配。符号链接默认跳过；`followSymlinks: true` 时目标必须仍在被索引
根目录内并检测环路。

`ctx_execute_file`、`ctx_index` 和目录遍历会拒绝敏感路径：`.env`、`.env.*`、
`*.pem`、`*.key`、`id_rsa`/`id_dsa`/`id_ecdsa`/`id_ed25519`、凭据文件
（`credentials`、`credentials.json`、`secrets.json`、`.git-credentials`、
`.netrc`、`.npmrc`、`.pypirc`）以及 `.ssh`、`.aws`、`.gnupg`、`.kube`、
`.docker` 目录内路径。

## 抓取 URL

`ctx_fetch_and_index` 支持单 `url` 或 `requests: [{url, source?}]`（最多 8 个），
可选 `concurrency`（1–8）、`force`、`ttl`（毫秒，默认 24 小时）。

- 仅允许 `http:` 与 `https:`。
- 始终封禁：链路本地/IMDS（`169.254.0.0/16`、`fe80::/10`）、`0.0.0.0/8`、
  多播/保留地址（`224.0.0.0+`、`ff00::/8`）及未指定 IPv6；会先解析域名再检查
  全部解析结果。
- 回环与 RFC1918 默认允许以方便本地开发；设置
  `RPI_CONTEXT_MODE_STRICT_FETCH=1` 可一并封禁。
- 重定向手动处理，最多 5 跳，每一跳重新做 SSRF 校验。
- 响应体上限 2 MiB、30 秒超时，读取前检查 `Content-Length`。
- `application/json`/`+json` 美化格式；HTML/XHTML/XML 转为文本（移除
  script/style/nav/footer）；其他按文本保存。需要 JavaScript 渲染的页面请先保存
  为文件再 `ctx_index`。
- 缓存键包含 `source` 与 `url`；缓存命中只返回元数据和 `ctx_search` 指引，不返回
  页面正文。

## 安全与限制

- 这是上下文节省工具，不是安全边界。请把页面/文件内容视为不可信数据；
  `ctx_execute`/`ctx_batch_execute` 有意允许任意命令和网络访问，只提供拒绝式
  规则。
- 与 `pi-context-mode` 相比，本扩展**不包含**：跨宿主会话捕获与压缩恢复、来自
  宿主 transcript 的会话时间线事件、多适配器 hook 安装、Node CLI/子代理集成、
  托管 Insight 仪表盘、npm 自动升级。`ctx_insight` 是本地报告，`ctx_upgrade`
  只打印升级命令。
- `ctx_purge` 删除项目知识库/抓取缓存/指标或匹配 `source` 的来源，不会删除会话
  转录。

## `/context-mode` 命令

```text
/context-mode [status|stats|insight|doctor|purge confirm]
```

- `status`（默认）：版本、存储路径和当前进程工作目录对应的索引统计。
- `stats` / `insight` / `doctor`：与对应工具相同的报告。
- `purge confirm`：必须显式确认，清空项目知识库与指标；直接 `purge` 会拒绝并
  打印提示。

## 开发验证

```sh
cargo fmt --all -- --check
cargo test --offline --locked
cargo clippy --offline --locked --all-targets --no-deps -- -D warnings
cargo build --offline --locked --release
```

测试覆盖分块、FTS5 索引/检索/清理、回退检索、schema/prompt 元数据、路径边界与
敏感文件、目录遍历、shell 执行、超时、取消、输出上限、execute_file 注入、batch
检索、purge 确认、stats/insight/doctor 输出、poll/cancel/lifecycle 处理。发布
打包脚本位于 `scripts/release-asset.py`，工作流构建 6 个平台归档以及可选的
`rpi-context-mode-skill.tar.gz`。
