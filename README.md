# qing-proxy

用 Rust 重写的 true-access 本地代理（原 `true-access/helper/proxy.js`），独立项目，命令简写 **`qp`**。

- 仅监听 `127.0.0.1:<port>`（默认 `17890`），接收 HTTP / HTTPS CONNECT / WebSocket 请求
- DoH（`https://1.1.1.1/dns-query?name=<域名>&type=A`）解析真实 IP，缓存到 `~/.true-access/dns_cache.json`（与 true-access 共用格式）
- 出站可绑定本机物理网卡 IPv4（`directExit` / `bindAddress`），自动识别时排除 Mihomo/TUN/Clash/VPN 等虚拟网卡
- 系统托盘：Windows 通知区域、macOS 菜单栏（Accessory 策略，不显示 Dock 图标），菜单含状态、挂起/恢复代理、打开日志目录、打开配置目录、退出
- 日志按天滚动：`qing-proxy-YYYY-MM-DD.log`，默认保留最近 3 天
- 控制接口与 true-access helper 完全兼容：`/__health` 返回 `name: "true-access"`、`ok: true`

## 构建

```bash
cd /d/abc/qing-proxy
cargo build --release
# 产物：target/release/qp.exe（Linux/macOS 为 target/release/qp）
```

> 本机（Windows）默认 MSVC 工具链缺少链接器（PATH 中的 `link.exe` 是 Git 自带 link，不是 MSVC linker），需用 GNU 工具链并加入 MinGW：
> ```bash
> export PATH="/c/msys64/mingw64/bin:$PATH"
> cargo +stable-x86_64-pc-windows-gnu build --release
> ```
> macOS 直接 `cargo build --release`。Linux 需系统带 GTK 开发库且托盘不在本平台启用（自动回退前台 serve）。

## 配置

配置文件路径优先级：`--config <文件>` > 环境变量 `QP_CONFIG` > 平台配置目录：

- Windows：`%APPDATA%\qing-proxy\config.toml`
- macOS：`~/Library/Application Support/qing-proxy/config.toml`
- Linux：`~/.config/qing-proxy/config.toml`

默认配置（首次运行自动使用默认值，`qp config set` 会创建文件）：

```toml
port = 17890            # 仅监听 127.0.0.1
direct_exit = true      # 是否绑定本机物理网卡 IPv4 直连出口
bind = ""               # 指定出口 IPv4；空=自动识别物理网卡
cache_path = ""         # 空=~/.true-access/dns_cache.json
log_dir = ""            # 空=平台本地数据目录/qing-proxy/logs（Windows: %LOCALAPPDATA%\qing-proxy\logs）
log_retain_days = 3     # 按天滚动日志保留天数
tray = true             # 无参数执行 qp 时是否以托盘模式启动
```

```bash
qp config                          # 查看配置与有效路径
qp config path                     # 只输出配置文件路径
qp config set port=17890 bind=192.0.2.10
qp config set direct_exit=false    # 运行中会立即 POST /__config 生效
```

`direct_exit`/`bind` 修改会实时应用到运行中的代理；`port`/`cache_path` 修改需 `qp restart`。

## 命令（true-access 调用入口）

```bash
qp                         # 无参数：按配置以托盘模式启动（托盘不可用平台自动回退前台 serve）
qp serve [选项]            # 前台无托盘运行（供 true-access Native Messaging 启动器调用）
qp tray [选项]             # 托盘/菜单栏模式运行
qp start [--tray] [选项]   # 后台启动并等待健康检查通过；--tray 以托盘模式启动
qp status                  # 检查运行状态：运行中退出码 0，未运行退出码 1
qp stop                    # 停止（POST /__shutdown 并等待端口关闭）
qp restart [--tray] [选项] # 重启
qp refresh [域名...]       # 刷新指定域名（省略则刷新缓存中全部域名）的 DoH 解析
qp --help / --version
```

选项：`--port/-p <端口>`、`--cache/-c <文件>`、`--bind <IPv4>`、`--no-bind`、`--config <文件>`、`--log-dir <目录>`、`--tray`/`--no-tray`。

兼容原 true-access 原生启动器的裸参数调用：

```bash
qp --port 17890 --cache ~/.true-access/dns_cache.json --bind 192.0.2.10
qp --port 17890 --cache ~/.true-access/dns_cache.json --no-bind
```

（若首参数为选项则按 `serve` 处理。）

### true-access 对接方式

`true-access` 的 Native Messaging 启动器只需把启动 `node helper/proxy.js --port ... --cache ... --bind ...` 改为启动 `qp serve --port ... --cache ... --bind ...`（或裸参数形式）；其余无需改动：

- `GET /__health`：`{ ok:true, name:"true-access", cachePath, hosts, bindAddress, directExit, runtime, runtimePath, implementation:"qing-proxy" }`
- `POST /__refresh`：`{ hosts: [...] }`（省略/空数组刷新全部缓存域名）
- `POST /__shutdown`：停止进程
- `GET/POST /__config`：`{ directExit, bindIp }`，返回 `{ ok, directExit, bindAddress }`

## 日志

- 目录：配置 `log_dir` 或平台默认（Windows `%LOCALAPPDATA%\qing-proxy\logs`，macOS `~/Library/Application Support/qing-proxy/logs`）
- 文件：`qing-proxy-YYYY-MM-DD.log`，按本地日期滚动，保留今天及之前共 `log_retain_days` 天（默认 3）
- 记录启动参数、监听地址/绑定出口、出口配置更新、DNS 按需解析/批量刷新/解析失败、CONNECT 失败、挂起/恢复、停止、托盘事件与错误

## 托盘说明

- Windows：托盘图标，右键菜单「状态 / 挂起代理 / 打开日志目录 / 打开配置目录 / 退出」；托盘模式会脱离控制台窗口
- macOS：菜单栏图标（`ActivationPolicy::Accessory`，不显示 Dock 图标），菜单项同上；「挂起代理」关闭监听端口，选择「恢复代理」重新监听同一端口
- 停止/重启请使用 `qp stop` / `qp restart`，或托盘菜单「退出」

## 测试

```bash
export PATH="/c/msys64/mingw64/bin:$PATH"   # Windows 仅 GNU 工具链需要
cargo +stable-x86_64-pc-windows-gnu test    # 或 cargo test
```

覆盖：配置/端口解析、IPv4 与 host:port 解析、DoH 应答解析、缓存清洗、日志保留 3 天、控制接口、挂起/恢复与停止。
