# Bilibili Index-Translate 本地代理

# ！！！注：该项目只用于在本地添加代理，将 index-translate 的公网接口接入本地浏览器的第三方插件，index-translate提供有公开的接口，但在第三方插件中不可用，项目仅为解决此问题。
把 Bilibili 免费的 [Index-Translate API](https://index-translate.bilibili.com/) 包装为 OpenAI 兼容服务，供陪读蛙、沉浸式翻译和其他兼容客户端调用。

项目使用 Rust 原生程序运行。仓库根目录的 Windows x64 版本为 `index-translate-proxy.exe`，可直接使用，不需要预装 Python、Rust 或第三方运行库。版本标签会通过 GitHub Actions 构建 Windows x64、macOS Intel、macOS Apple Silicon、Linux x64 和 Linux ARM64 便携包。

## 功能

- 始终注入 `chat_template_kwargs.enable_thinking=false`，默认使用 `temperature=0`。
- 默认模型为 `Index-Translate-35B-A3B`，也提供 `Index-Translate-9B` 和 `Index-Translate-2B`。
- 提供 OpenAI Chat Completions、Responses、Completions、模型列表、健康检查和 CORS 预检接口。
- Chat Completions 请求使用上游 SSE。流式客户端接收 SSE，非流式客户端收到聚合后的 JSON。
- 默认直连优先，再回退到显式配置或环境中的网络代理。
- 配置请求体、并发和响应大小上限。默认不记录翻译正文。

## Windows 使用

### 目标发行包

仓库根目录包含 Windows x64 原生可执行程序，用户无需安装 Rust。

Windows 版本以单个 exe 作为 TUI 和 CLI 入口。开机自启动还需要将 `start_hidden.vbs` 与 exe 保存在同一目录。

### 直接运行仓库内的 Windows 版本

如果使用仓库内的 Windows x64 程序，在项目目录直接执行：

```powershell
.\index-translate-proxy.exe
```

程序默认进入中文 TUI。使用方向键或 `j`/`k` 移动，按 Enter 执行，按 `1`–`7` 执行服务操作，按 `8`、`9`、`0` 复制模型名称、Base URL 和 API Key。也可以点击连接信息旁的复制按钮。按 `q`、Esc 或 Ctrl+C 退出。后台操作完成后才可以退出，已启动的代理会在 TUI 退出后继续运行。

服务运行状态、开机自启动和静默启动设置都会在菜单中显示“已开启”或“已关闭”。静默启动默认开启，自启动时不会显示命令行窗口。选择“静默启动”可切换设置，关闭后登录启动会显示控制台窗口。

如果要从源码重新构建，才需要 Rust stable 工具链：

```powershell
cargo build --release
.\target\release\index-translate-proxy.exe
```

命令行参数示例：

```powershell
.\index-translate-proxy.exe menu
```

## macOS 和 Linux

原生程序支持 `serve`、`start`、`test`、`setup`、`enable`、`stop`、`disable`、`status`、`restart` 和 `doctor` 命令。各平台 Release 包由版本标签触发构建，v0.2.1 起提供 Windows x64、macOS Intel、macOS Apple Silicon、Linux x64 和 Linux ARM64 附件。Linux ARM64 包使用 glibc 目标，适用于与构建环境兼容的 Linux 发行版。

Release 附件同时提供平台专用的原生可执行文件和完整压缩包。下载与当前系统和处理器架构匹配的原生单文件，赋予可执行权限后运行即可进入中文 TUI。Linux ARM64 目前按 glibc 构建。

也可以使用一行命令安装并立即启动 TUI。脚本会识别 macOS/Linux 与 CPU 架构，把程序安装到 `~/.local/bin/index-translate-proxy`。需要固定版本时，设置 `INDEX_TRANSLATE_VERSION`，例如 `v0.2.1`。脚本运行需要系统自带的 `curl`。

```bash
curl -fsSL https://github.com/zzhlunark/bili-translate-proxy/releases/latest/download/install.sh | sh
```

安装到固定目录后，可以在 TUI 中启用登录自启动。Linux 的 systemd 用户服务和 macOS 的 launchd 配置都会引用该安装路径。也可以在前台运行 `serve`。从源码构建的命令为：

```bash
cargo build --release
./target/release/index-translate-proxy serve
```

## 客户端配置

将翻译服务设为“自定义 / OpenAI 兼容服务”。

| 配置项 | 值 |
|---|---|
| API 地址 / Base URL | `http://127.0.0.1:8080/v1` |
| 模型 | `Index-Translate-35B-A3B` |
| API Key | 任意字符串，例如 `index` |

模型列表接口会返回：

- `Index-Translate-35B-A3B`
- `Index-Translate-9B`
- `Index-Translate-2B`

## 命令行

```text
index-translate-proxy
index-translate-proxy serve [--port 8080] [--host 127.0.0.1] [--model ...] [--api-base ...] [--upstream-proxy ...] [--proxy-mode direct-first|proxy-only|direct-only] [--max-aggregate-requests N] [--max-buffer-memory-bytes BYTES]
index-translate-proxy menu
index-translate-proxy start
index-translate-proxy test
index-translate-proxy setup
index-translate-proxy enable
index-translate-proxy stop
index-translate-proxy disable
index-translate-proxy status
index-translate-proxy restart
index-translate-proxy doctor
```

不带子命令时会打开中文 TUI。`serve` 会在前台运行代理服务。`--host` 默认为 `127.0.0.1`，端口默认为 `8080`，上游模型默认为 `Index-Translate-35B-A3B`，API 地址默认为 `https://index-translate.bilibili.com/v1`。将 host 设为 `0.0.0.0` 会监听局域网接口，只应在可信网络中使用。

Windows 下推荐使用 CLI 管理后台服务。`start` 会在后台启动代理，不创建控制台窗口，不修改开机启动设置。`stop` 会停止当前配置对应的后台代理。`restart` 会先停止再以后台方式启动代理。`enable` 会注册当前用户登录时自动启动，并立即启动后台代理。`disable` 会取消当前用户的开机启动并停止代理。`status` 可以检查代理是否正在运行。

```powershell
.\index-translate-proxy.exe start
.\index-translate-proxy.exe status
.\index-translate-proxy.exe restart
.\index-translate-proxy.exe stop
.\index-translate-proxy.exe enable
.\index-translate-proxy.exe disable
```

原生 Windows 后台入口使用隐藏启动器并监督代理进程，正常运行时不会占用任务栏。只有执行 CLI 管理命令时才会在当前终端显示输出。

直接运行 `index-translate-proxy.exe` 或运行 `index-translate-proxy menu` 都会打开 TUI。菜单提供后台启动、停止、重启、启用或取消开机启动、静默启动设置、状态检查和上游测试。选择退出只关闭 UI，已经启动的后台代理会继续运行。连接信息中的 API Key 是示例值 `index`，当前本地代理接受任意客户端 API Key。Windows 图标会嵌入重新构建的 exe，图标源文件位于 `assets/index-translate.ico`。

显式代理可通过 `--upstream-proxy http://127.0.0.1:7890` 或环境变量 `INDEX_TRANSLATE_UPSTREAM_PROXY` 指定。在 `direct-first` 模式下，代理环境变量也可作为直连失败后的回退路径。

代理路由模式可用 `--proxy-mode direct-first|proxy-only|direct-only` 设置，也可以在 TOML 中使用 `proxy_mode`。默认 `direct-first`，先直连，再按现有回退规则尝试代理。`proxy-only` 只走显式代理或环境代理，未配置代理时启动会报错。`direct-only` 始终直连并忽略代理配置。

可以使用 TOML 配置文件和 `--config` 参数保存运行配置。例如：

```toml
host = "127.0.0.1"
port = 8080
model = "Index-Translate-35B-A3B"
api_base = "https://index-translate.bilibili.com/v1"
max_inflight = 128
max_request_bytes = 16777216
max_response_bytes = 33554432
proxy_mode = "direct-first"
max_aggregate_requests = 4
max_buffer_memory_bytes = 201326592
```

环境变量 `INDEX_TRANSLATE_CONFIG` 可以指定配置文件路径。命令行参数优先级高于配置文件。

运行中的服务不会热加载配置文件。修改配置后需要重启服务。

## HTTP 接口

- `POST /v1/chat/completions`，核心翻译接口，支持 SSE。
- `POST /v1/responses`，Responses 兼容接口。
- `POST /v1/completions`，兼容补全接口。
- `GET /v1/models` 和 `GET /models`，返回可用模型。
- `GET /`、`GET /healthz` 和 `GET /v1/healthz`，健康检查。
- `OPTIONS`，CORS 预检。

## 兼容行为与资源边界

| Header | 上游请求处理 | 返回客户端时的处理 |
|---|---|---|
| `Content-Type` | 固定为 `application/json` | 若上游提供则转发 |
| `User-Agent` | 固定为 `Index-Translate-Proxy/2.0` | 不转发 |
| `Host`、`Content-Length` | 由 HTTP 客户端库根据上游 URL 和序列化后的 JSON 生成 | 不转发 |
| `Accept-Encoding` / `Content-Encoding` | 压缩协商由 HTTP 客户端库处理 | gzip、Brotli 和 deflate 会自动解压，压缩头不会原样转发 |
| `Authorization`、`Cookie`、`Referer` | 不从客户端透传 | 不从上游响应透传 |
| hop-by-hop headers，例如 `Connection`、`Transfer-Encoding`、`Upgrade` | 不从客户端透传 | 不透传 |
| `Cache-Control`、`Retry-After` | 不透传 | 若上游提供则转发 |

原生实现只把标准化后的 JSON 请求体发送到上游，不透传客户端提供的请求头。响应只复制表中列出的头。

转发请求时保留客户端 JSON 字段及嵌套对象的顺序，包括 `messages` 和 `response_format` 中的 JSON Schema。覆盖已有字段时保留字段位置，新增默认字段追加到对象末尾。

流式 Chat Completions 会转发上游 SSE 内容。非流式 Chat Completions 会聚合 SSE 事件为一个 JSON 响应。聚合器按 `tool_calls.index` 合并工具调用，并拼接分片的 `function.arguments`。上游工具调用索引用于分片合并，不会出现在最终工具调用对象中。`finish_reason`、`usage` 和 `system_fingerprint` 使用最后一个非空值，`usage` 未提供时结果中的字段为 `null`。缺少或格式错误的工具调用索引会返回上游格式错误。代理不会自动请求上游附带 `usage`。

默认资源限制如下。`max_inflight` 限制同时处理的上游请求数，流式请求会一直占用一个名额直到流结束。`max_connections` 限制同时接受的本地连接数。`max_aggregate_requests` 限制同时执行非流式 Chat Completions SSE 聚合的请求数。`max_response_bytes` 是每个上游响应的读取上限。`max_buffer_memory_bytes` 为缓冲内容设置全局预算。它是针对客户端请求体、非流式 SSE 聚合和缓冲上游错误响应的保守估算，不包括运行时、连接池等固定开销，也不是进程 RSS 的硬上限。

| 配置项 | 默认值 | 作用 |
|---|---:|---|
| `max_inflight` | 128 | 同时处理的上游请求数 |
| `max_connections` | 256 | 同时接受的本地 TCP 连接数 |
| `max_aggregate_requests` | 4 | 同时执行非流式 Chat Completions SSE 聚合的请求数 |
| `max_request_bytes` | 16 MiB | 单个客户端请求体上限 |
| `max_response_bytes` | 32 MiB | 单个上游响应上限，流式、错误响应和非流式聚合均受限 |
| `max_buffer_memory_bytes` | 192 MiB | 客户端请求体、非流式 SSE 聚合和缓冲上游错误响应的估算缓冲预算，包含保留 JSON 字段顺序所需的对象开销余量 |

当聚合并发槽位已满或缓冲预算不足时，新请求会收到 `503 Service Unavailable` 和 `Retry-After: 1`，可稍后重试。单次缓冲响应仍受 `max_response_bytes` 限制。此预算约束明确计入的缓冲数据，不应理解为总内存占用或完整 RSS 上限。

非流式 Chat Completions 聚合在等待上游字节超过 `stream_idle_timeout_secs`（默认 45 秒）时返回 `504` 和 `upstream SSE idle timeout`。聚合期间达到 `upstream_timeout_secs`（默认 180 秒）总请求时限时返回 `504` 和 `upstream SSE request timeout`。

Rust 原生实现启用 rustls 和编译进依赖的 WebPKI 根证书，不依赖操作系统证书存储。证书根集合会随依赖版本更新。

## 开发验证

```powershell
cargo fmt --all -- --check
cargo test
cargo build --release
```

真实上游连通性检查需要网络访问 Bilibili API：

```powershell
.\index-translate-proxy.exe test
```

## 隐私

翻译文本会发送到 Bilibili 公网接口。不要提交涉密内容。原生程序默认只向标准错误输出请求路由、模型等运行元数据，不记录翻译正文。网络代理凭据不会写入诊断日志。
