# Bilibili Index-Translate 本地代理

把 Bilibili 免费的 [Index-Translate API](https://index-translate.bilibili.com/) 包装为 OpenAI 兼容服务，供陪读蛙、沉浸式翻译和其他兼容客户端调用。

项目正在迁移到 Rust 原生程序。原生程序打包后无需预装 Python、Rust 或第三方运行库。当前仓库包含 Rust 新实现和旧版 Python 实现。此工作分支尚未发布经过验证的 Windows、Linux、macOS 安装包，因此现在从源码运行 Rust 版需要安装 Rust 工具链。现有 Python 入口和启动脚本仍运行旧实现，需要 Python 3.8 或更高版本。

## 功能

- 始终注入 `chat_template_kwargs.enable_thinking=false`，默认使用 `temperature=0`。
- 默认模型为 `Index-Translate-35B-A3B`，也提供 `Index-Translate-9B` 和 `Index-Translate-2B`。
- 提供 OpenAI Chat Completions、Responses、Completions、模型列表、健康检查和 CORS 预检接口。
- Chat Completions 请求使用上游 SSE。流式客户端接收 SSE，非流式客户端收到聚合后的 JSON。
- 默认直连优先，再回退到显式配置或环境中的网络代理。
- 配置请求体、并发和响应大小上限。默认不记录翻译正文。

## Windows 使用

### 目标发行包

计划中的发行包会包含原生可执行程序和 Windows 启动脚本，用户无需安装 Python 或 Rust。此工作分支还没有生成经过验证的安装包。

当前 `setup.bat`、`run_windows.bat`、`install_autostart.bat`、`stop_proxy.bat` 和 `uninstall.bat` 会优先使用同目录的原生程序，也保留 Python 旧实现作为回退路径。

### 从源码构建和运行

安装 Rust stable 工具链后，在项目目录执行：

```powershell
cargo build --release
.\target\release\index-translate-proxy.exe serve
```

命令行参数示例：

```powershell
.\target\release\index-translate-proxy.exe serve --port 8080 --host 127.0.0.1 --model Index-Translate-35B-A3B
```

## macOS 和 Linux

原生程序支持 `serve`、`test`、`setup`、`install`、`stop` 和 `uninstall` 命令。跨平台发行包和各平台生命周期命令仍需在对应系统上构建、安装和验证。在获得对应平台验证的发行包之前，不应把 Rust 源码目录视为即开即用的安装包。

Linux 的 systemd 用户服务和 macOS 的 launchd 配置由 `install` 管理。也可以在前台运行 `serve`。从源码构建的命令为：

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
index-translate-proxy [serve] [--port 8080] [--host 127.0.0.1] [--model ...] [--api-base ...] [--upstream-proxy ...]
index-translate-proxy test
index-translate-proxy setup
index-translate-proxy install
index-translate-proxy stop
index-translate-proxy uninstall
index-translate-proxy status
index-translate-proxy restart
index-translate-proxy doctor
```

`serve` 是默认命令。`--host` 默认为 `127.0.0.1`，端口默认为 `8080`，上游模型默认为 `Index-Translate-35B-A3B`，API 地址默认为 `https://index-translate.bilibili.com/v1`。将 host 设为 `0.0.0.0` 会监听局域网接口，只应在可信网络中使用。

显式代理可通过 `--upstream-proxy http://127.0.0.1:7890` 或环境变量 `INDEX_TRANSLATE_UPSTREAM_PROXY` 指定。未指定时会使用代理环境变量作为直连失败后的回退路径。

可以使用 TOML 配置文件和 `--config` 参数保存运行配置。例如：

```toml
host = "127.0.0.1"
port = 8080
model = "Index-Translate-35B-A3B"
api_base = "https://index-translate.bilibili.com/v1"
max_inflight = 128
max_request_bytes = 16777216
max_response_bytes = 33554432
```

环境变量 `INDEX_TRANSLATE_CONFIG` 可以指定配置文件路径。命令行参数优先级高于配置文件。

当前 Python 版 CLI 仍可单独使用：

```text
python proxy.py serve [--port 8080] [--host 127.0.0.1] [--model ...] [--api-base ...] [--upstream-proxy ...]
```

它依赖 Python 3.8 或更高版本。原生程序包不依赖 Python，但当前仓库还没有经过跨平台验证的发行包。

## HTTP 接口

- `POST /v1/chat/completions`，核心翻译接口，支持 SSE。
- `POST /v1/responses`，Responses 兼容接口。
- `POST /v1/completions`，兼容补全接口。
- `GET /v1/models` 和 `GET /models`，返回可用模型。
- `GET /`、`GET /healthz` 和 `GET /v1/healthz`，健康检查。
- `OPTIONS`，CORS 预检。

## 开发验证

```powershell
cargo fmt --all -- --check
cargo test
cargo build --release
```

真实上游连通性检查需要网络访问 Bilibili API：

```powershell
.\target\release\index-translate-proxy.exe test
```

## 隐私

翻译文本会发送到 Bilibili 公网接口。不要提交涉密内容。原生程序默认只向标准错误输出请求路由、模型等运行元数据，不记录翻译正文。网络代理凭据不会写入诊断日志。
