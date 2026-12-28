# XiaoAI Sound

面向已开启 SSH 的小米小爱音箱（**LX06 小爱音箱 Pro** / **OH2P Xiaomi 智能音箱 Pro**）的一体化本地智能中枢项目，将**固件刷机与 OTA 重打包工具**、**音箱端 C 轻量桥接库与 AirPlay 1 接收器**、**Rust 服务端与 Web 控制台**整合在同一仓库中。

## 核心能力

- **私有局域网自动发现与双端零 IP 握手协议**：
  - 音箱上电未绑定时自动发送 `ANNOUNCE` 信标，服务端支持局域网广播扫描（`XIAOAI_DISCOVER`）识别机型（`LX06`/`OH2P`）、固件版本与硬件 `MAC`。
  - **老设备按 MAC 自动重连**：已绑定设备在路由器 DHCP 重新分配 IP 后由服务端按 MAC 自动刷新 IP 并重连；**新设备网页一键纳管**：未绑定的新音箱出现在 Web 控制台「发现未绑定音箱」列表，点击「连接并纳管」即完成 `CONNECT` 握手（音箱直接从握手包源地址学习服务端 IP，服务端按出站网卡自动推导媒体流地址，双端均无需手填 IP）。
- **音箱端极简部署**：音箱 `/data` 下仅保留 1 个统一控制脚本 `/data/init.sh` 与 1 个 `/data/xiaoai/` 目录（LX06 另含约 110 KB 的 `usb-audio/` 子目录），无常驻脚本进程。
- **三模式语音引擎 + 双向文字劫持与放行（支持单音箱独立规则）**：
  - `native`（原厂小爱模式）：支持按音箱勾选开启**部分文字零漏音劫持**（前缀 `^` / 精确 `=` / 包含匹配 + 前缀剥离），命中关键词转交本地大模型或快路径，未命中 100% 走原厂小爱。
  - `llm`（全量文字劫持模式）：复用小爱免费云端 ASR，默认全量拦截原厂播报并交由本服务处理（共享触发前缀自动剥离），同时支持按音箱勾选开启**原厂白名单反向放行**（如闹钟、倒计时、蓝牙等指令直接放行回原厂小爱原生执行）。
  - **逐词精细配置**：劫持规则与放行规则统一管理，每条词均可独立开关、指定生效音箱（全部 / 指定单台或多台）；劫持词还支持逐条配置前缀剥离与命中后指定专属 AI 预设（如不同唤醒关键词直连不同大模型，全量文字与纯音频模式同样生效）。
  - `llm_audio`（纯音频隔离模式）：底层截断音频流并转发至外部 Whisper / OpenAI Realtime ASR（同样支持触发前缀剥离）。
- **红外学习与可选老固件防死机热补丁**：支持在 Web 控制台选择音箱直接触发红外学习与抓取上次米家码；针对老版固件（LX06 `1.94.41` / OH2P `1.62.41`）中 `libir-agent-codec.so` 的 `ir_code_decode` 缺 `\0` 越界导致红灯重启的问题，提供**独立可选、自检退让式**的 `libir_fix.so` 热补丁（官方后续固件修复后可通过 `/data/init.sh ir-fix disable` 或直接删除该文件零残留移除，不影响 Hub 任何功能）。
- **多源能力集成与多套 AI 预设**：支持 OpenAI / Anthropic 协议大模型（自动获取模型列表、自动兼容推理思考参数），支持配置**多套命名 AI 预设（`llm_profiles`）**并为不同音箱分别绑定不同的 API、模型与系统提示词；集成 Home Assistant REST 控制、MCP 外部工具自动发现与调用、天气查询、网页搜索、本地 NAS / Navidrome / 网易云音乐播放与队列续播。
- **音箱端原生 C 版 AirPlay 1**：基于 `shairport-sync 4.3.7` 交叉编译（383 KB，常驻约 1.1 MB RAM），默认通过内置 `tinysvcmdns` 广播（不因原厂重启 `mdnsd` 掉线，兼容 LX06 与 OH2P），走 ALSA `default` 混音通道与小爱 TTS / 音量闪避无缝共存。
- **LX06 USB Audio Class 2.0 双向声卡（保留原生 6 麦降噪）**：通过 `f_uac2.ko` + OH2P `usb` 守护进程 + `libusbvoip.so` 让 LX06 像 OH2P 一样通过 USB 变身电脑外置音响与 6 麦降噪 USB 麦克风；同时集成进 `speaker/deploy.sh`、GitHub Release 产物与 `firmware/patcher/patches/LX06/` 固件补丁（OH2P 原生自带 UAC2，自动跳过），详见 [docs/lx06-usb-audio.md](docs/lx06-usb-audio.md)。
- **支持音箱端自托管（编译期精简 + 免 NAS / 电脑）**：通过 Cargo Feature 编译期裁剪掉 OTA 重打包与本地磁盘曲库扫描后（全平台时区均直接读取系统 `/usr/share/zoneinfo/`，零内嵌时区表膨胀），音箱精简版 `xiaoai-hub-speaker-arm64` 静态二进制仅 **3.8 MB**（UBIFS 压缩实占 **3.0 MB**，常驻仅 **~2–3 MB 内存**），可直接部署到 OH2P 或 LX06 音箱本机运行，支持 `127.0.0.1` 本机自发现与跨设备局域网纳管，Web 控制台自动隐藏「固件与 OTA」及「本地目录曲库」；NAS / Mac / Docker 完整版则自动启用全部功能。
- **内置固件解包、补丁打包与 OTA 保留 Root 服务**：集成进 `xiaoai-hub` 服务端与 Web 控制台（零 Node.js / Python 3 依赖），支持查询小米官方最新固件、在线/本地上传 `.bin` 自动打补丁重打包，并支持音箱 `/data/ota-hook.sh` 在原厂 OTA 升级时自动经由 Hub 重打包并校验 SHA256 后刷入非活动分区，升级不丢 SSH 和 `/data`。

---

## 支持机型

| 型号代号 | 产品名称 | 架构与运行库 | 实机验证状态 |
| --- | --- | --- | --- |
| `LX06` | 小爱音箱 Pro | ARMv7 Cortex-A7 / glibc 2.25 | 固件补丁、语音桥接、红外修复、AirPlay 1、Hub 全链路已实机验证 |
| `OH2P` | Xiaomi 智能音箱 Pro | ARMv7 Cortex-A7 / glibc 2.25 | 固件补丁、USB 刷机与二进制依赖（ALSA / `libdns_sd` / 静态 mbedTLS）已对齐兼容 |

---

## 仓库结构

```text
.
├── README.md                    # 项目总览与完整使用指南
├── THIRD_PARTY.md               # 外部上游仓库来源、许可证与补丁说明
├── hub/                         # Rust 服务端 + 嵌入式 Web 控制台 + 内置 OTA 服务
│   ├── Cargo.toml
│   ├── config.example.yaml      # 配置模板（复制为 config.yaml 使用）
│   ├── src/
│   │   ├── main.rs              # 入口、配置热重载、UDP/HTTP 服务与优雅退出
│   │   ├── http_server.rs       # Web 控制台、REST API、本地音乐流、OTA 接口
│   │   ├── ota.rs               # 小米 OTA 查询、补丁重打包、产物管理与音箱钩子接口
│   │   ├── router.rs            # 语音路由、原厂部分劫持、快路径、连续对话状态机
│   │   ├── llm.rs               # OpenAI / Anthropic 对话与工具调用引擎
│   │   ├── asr.rs               # Whisper HTTP / OpenAI Realtime 流式 ASR 与本地 VAD
│   │   ├── protocol.rs          # 与音箱 libxiaoai_bridge.so 的 UDP 双向控制协议
│   │   └── tools/               # Home Assistant / 红外 / 多源音乐 / MCP / 天气 / 搜索
│   ├── web/index.html           # 单文件无框架 Web 控制台（内嵌进二进制）
│   └── deploy/                  # macOS LaunchAgent / Linux systemd / Docker / musl 交叉构建
├── speaker/                     # 音箱端运行组件（LX06 & OH2P 通用）
│   ├── init.sh                  # 部署为 /data/init.sh（开机自启 + 全部管理命令，含本机 Hub 托管）
│   ├── deploy.sh                # 一键编译并部署全部音箱组件
│   ├── deploy-hub.sh            # 一键交叉编译并部署 xiaoai-hub 到音箱本机自托管（OH2P / LX06）
│   ├── hook/                    # C LD_PRELOAD 桥接与红外修复库
│   │   ├── xiaoai_bridge.c      # 语音拦截/转发、UDP 控制、红外学习与发射
│   │   ├── ir_fix.c             # 可选老固件热补丁（miio_helper / mico_ir_agent 红外解码缺 \0 修复，官方修复后可移除）
│   │   └── build.sh             # Zig ARMv7 交叉编译脚本
│   ├── airplay/                 # 独立 C 版 AirPlay 1（shairport-sync 4.3.7）
│   │   ├── build.sh             # 自动拉取固定版本上游源码、打补丁并静态交叉编译
│   │   ├── deploy.sh            # 单独更新或重命名 AirPlay
│   │   └── shairport-sync.conf  # ALSA default 混音 + dns-sd 配置模板
│   └── usb-audio/               # LX06 专属 USB Audio Class 2.0（6 麦降噪 USB 声卡）
│       ├── f_uac2/              # Linux 4.9.61 UAC2 内核驱动源码（含 OH2P 兼容补丁）
│       ├── f_uac2.ko            # 预编译 AArch64 4.9.61 内核模块
│       ├── usb                  # OH2P 原厂 UAC2 音频桥接守护进程
│       ├── libusbvoip.c         # VOIP FIFO -> USB FIFO 预加载重定向源码
│       ├── build.sh             # Zig 交叉编译 libusbvoip.so 与资产校验
│       └── usb_audio.sh         # LX06 USB 音频启停与状态管理脚本
├── docs/
│   └── lx06-usb-audio.md        # LX06 USB Audio Class 2.0 架构与验证说明
└── firmware/                    # 固件解包、打补丁、重打包与 USB 刷机工具
    ├── README.md                # LX06 / OH2P 刷机与 OTA 升级详细教程
    ├── LICENSE-LGPL-3.0         # 上游固件工具许可证
    ├── flash-tool/              # macOS Amlogic USB 刷机脚本
    ├── images/                  # 刷机指引配图
    └── patcher/                 # 解包、补丁（SSH/Login/OTA Hook/Init/LX06 USB Audio）、重打包工具（零 Node/Python，由 xiaoai-hub fw 驱动）
        ├── patches/             # 01-ssh / 02-login / 03-ota / 04-start / LX06/05-usb-audio.sh
        └── src/                 # hub-bin.sh / repack-ota.sh / extract.sh / patch.sh / squashfs.sh / build.sh
```

---

## 系统架构

```mermaid
flowchart LR
  subgraph Speaker["音箱端 (LX06 / OH2P)"]
    AIVS["mico_aivs_lab + libxiaoai_bridge.so"]
    IR["miio_helper / mico_ir_agent + libir_fix.so"]
    AP["shairport-sync (AirPlay 1, TCP 5000)"]
    OTA["boardupgrade.sh -> /data/ota-hook.sh"]
    ALSA["ALSA default (mysoftvol + dmixer)"]
    AIVS --> ALSA
    AP --> ALSA
  end

  subgraph Hub["xiaoai-hub (Mac / NAS / Docker)"]
    UDP["UDP 19528 事件接收 / 19527 控制下发"]
    WEB["HTTP 8080 Web 控制台 & 媒体流"]
    ROUTER["语音路由 / 快路径 / LLM / ASR"]
    TOOLS["HA / 红外 / 音乐 / MCP"]
    OTASRV["OTA 查询与重打包服务 -> firmware/patcher"]
    UDP --> ROUTER
    ROUTER --> TOOLS
    WEB --> OTASRV
  end

  AIVS <-->|"UDP 19528 / 19527"| UDP
  AIVS -->|"HTTP /media/*"| WEB
  OTA -->|"POST /api/ota/repack (SHA256 校验)"| OTASRV
```

---

## 快速开始

### 1. 首次刷入补丁固件（开启 SSH 与 `/data/init.sh`）

详细步骤见 [firmware/README.md](firmware/README.md)。支持两种方式制作补丁固件：
- **通过 Hub Web 控制台（推荐）**：启动 `xiaoai-hub` 后打开 `http://127.0.0.1:8080` ->「固件与 OTA」-> 选择 `LX06` 或 `OH2P` -> 点击「下载并重打包」-> 下载 `root-patched.squashfs` 与配套内核后使用 `firmware/flash-tool` 刷入。
- **通过命令行**：
  ```bash
  cd firmware/patcher
  cp .env.example .env   # 设置 SSH_PASSWORD
  bash src/repack-ota.sh /path/to/mico_all_xxx.bin
  ```

### 2. 启动 `xiaoai-hub` 服务端

可以直接从 [GitHub Releases](https://github.com/931122/xiaoai-hub/releases) 下载预编译产物（支持完整版 `linux-amd64` / `linux-arm64` / `macos-arm64` / `macos-amd64`、音箱精简版 `xiaoai-hub-speaker-arm64.tar.gz`，以及音箱端 `xiaoai-speaker-armv7-lx06-oh2p.tar.gz`），或本地源码构建：

```bash
cd hub
cp config.example.yaml config.yaml
# 按需编辑 config.yaml（speakers 与 public_base_url 均可留默认，支持在 Web 控制台自动扫描纳管与按网卡自动推导 IP）
cargo build --release
./target/release/xiaoai-hub --config config.yaml
```

> 自动发布：推送 `v*` 标签（如 `git tag v0.1.0 && git push origin v0.1.0`）或在 GitHub Actions 手动触发 `Release` 工作流，即自动跑完测试、跨平台交叉编译全部服务端与音箱端产物并附带 `SHA256SUMS.txt` 发布到 Releases。

启动后访问浏览器 `http://127.0.0.1:8080` 即可在 Web 控制台完成所有可视化配置与设备调试（也可点击「固件与 OTA」管理固件打包）。

后台常驻部署方式：
- **音箱端本机自托管（免 NAS / 电脑）**：`./speaker/deploy-hub.sh <音箱IP>`（自动以 `--no-default-features` 交叉编译 3.8 MB 音箱精简版 `aarch64-unknown-linux-musl` 并推送至 `/data/xiaoai/xiaoai-hub`，默认写 `/tmp/xiaoai-hub.log` 保护 NAND 闪存，UBIFS 实占 3.0 MB、常驻 ~2–3 MB 内存；Web UI 自动隐藏 OTA 与本地目录扫描，仅保留音箱端全部实用功能；推荐优先部署在 `/data` 剩余 117 MB 的 OH2P，LX06 亦可运行）
- **macOS LaunchAgent**：`./hub/deploy/install-macos-service.sh install`
- **Linux NAS 静态二进制**：`./hub/deploy/build-linux.sh amd64`（或 `arm64`），配合 `hub/deploy/xiaoai-hub.service`
- **Docker Compose**（内置无 Node/Python 的轻量 OTA 重打包环境）：`cd hub/deploy && docker compose up -d --build`

### 3. 部署音箱端（Hook + 红外修复 + AirPlay 1）

需要本机已安装 Zig 0.14+（默认查找 `.toolchain/zig-macos-x86_64-0.14.0/zig` 或 `PATH` 中的 `zig`，可通过 `ZIG_BIN=...` 指定）。

```bash
# 也可直接下载 Release 中的 xiaoai-speaker-armv7-lx06-oh2p.tar.gz，无需本机安装 Zig；
# 如需本地编译 AirPlay，脚本会自动拉取上游源码并独立交叉编译（无需解包官方固件）
./speaker/deploy.sh 10.0.0.54 "小爱音箱Pro"
```

部署完成后音箱 `/data` 目录仅包含：
- `/data/init.sh`（固件开机自动拉起，同时作为统一管理命令）
- `/data/xiaoai/libxiaoai_bridge.so`
- `/data/xiaoai/libir_fix.so`
- `/data/xiaoai/shairport-sync`
- `/data/xiaoai/shairport-sync.conf`
- `/data/xiaoai/xiaoai-hub` + `/data/xiaoai/hub-config.yaml`（仅执行 `deploy-hub.sh` 启用音箱自托管时存在）
- `/data/xiaoai/usb-audio/`（仅未刷入新版内置固件的老 LX06 rootfs 自动热部署；刷入新版 LX06 固件后已按 OH2P 原厂目录结构内置，不占 `/data`）

多台音箱（例如第二台 OH2P）只需再执行一次：
```bash
./speaker/deploy.sh <OH2P_IP> "卧室小爱Pro"
```

---

## 音箱端常用管理命令

SSH 登录音箱后全部操作通过单个 `/data/init.sh` 完成：

```sh
/data/init.sh status                            # 查看 Hook、红外修复、AirPlay 与 OTA 钩子状态
/data/init.sh restart                           # 重启全部扩展服务
/data/init.sh stop                              # 停止扩展并恢复纯原厂服务
/data/init.sh airplay rename "客厅小爱Pro"       # 修改 AirPlay 显示名称并立即生效
/data/init.sh airplay restart                   # 仅重启 AirPlay（不中断小爱语音）
/data/init.sh ir-fix disable                    # 禁用可选红外解码热补丁（官方固件修复后可随时关闭）
/data/init.sh usb-audio status                  # 查看 LX06 USB Audio Class 2.0 声卡与 6 麦状态
/data/init.sh usb-audio disable                 # 禁用 LX06 USB 音频并恢复原厂 ALSA / mipns
/data/init.sh hub status                        # 查看音箱本机自托管 xiaoai-hub 运行状态与内存占用
/data/init.sh hub disable                       # 停用音箱本机 xiaoai-hub 自启
/data/init.sh ota-hook enable http://10.0.0.8:8080  # 启用 OTA 保留 Root 钩子
/data/init.sh ota-hook disable                  # 禁用 OTA 钩子（默认锁定原厂升级）
```

---

## 固件 OTA 升级（免拆免插线保留 Root）

本仓库的 `03-ota.patch` 采用**安全默认禁用 + Web 一键开启 OTA**机制：
1. **默认禁用升级**：音箱默认不存在 `/data/ota-hook.sh`，原厂 `ota` / `flash.sh` / `boardupgrade.sh` 均会被安全拦截，防止小米后台静默推送更新导致丢失 SSH。
2. **需要升级时**：
   - 在 Web 控制台 `http://127.0.0.1:8080` → **「固件与 OTA」** 直接点击对应音箱的 **「开启 OTA」**（无需登录 SSH 手动配置；也可以在音箱执行 `/data/init.sh ota-hook enable ...`）。
   - 触发原厂 OTA 或执行 `flash.sh <官方.bin>`：音箱会先把官方 `.bin` 上传到 `xiaoai-hub` 的 `POST /api/ota/repack`；Hub 自动解包校验、打齐 4 份补丁（含 `03-ota` 与 `/data/init.sh`）、校验 root 密码哈希与 40 MB 分区上限并流式传回 `root-patched.squashfs`；音箱核对 `X-OTA-SHA256` 一致后继续原厂升级流程写入非活动槽位并切换重启。
   - 升级完成后在网页点一下 **「禁用升级」** 即可重新锁定。

---

## 主要 HTTP API

若在 `hub/config.yaml` 中设置了 `server.admin_token`，除 `/health` 与 `/media/*` 外所有 `/api/*` 请求均需携带 `X-Admin-Token` 或 `Authorization: Bearer <token>`：

- 设备发现与语音：`GET /api/discovery`、`POST /api/discovery/scan`、`POST /api/discovery/adopt`、`POST /api/speakers/{id}/unbind`、`GET /api/speakers`、`POST /api/speakers/{id}/mode`、`POST /api/speakers/{id}/llm_profile`、`POST /api/speakers/{id}/tts`、`POST /api/speakers/{id}/volume`
- 文字劫持与放行：`GET|POST /api/hijack`、`POST /api/speakers/{id}/partial_hijack`、`POST /api/speakers/{id}/hijack/test`、`GET|POST /api/bypass`、`POST /api/speakers/{id}/llm_bypass`、`POST /api/speakers/{id}/bypass/test`
- 红外控制与学习：`POST /api/speakers/{id}/ir`、`POST /api/speakers/{id}/ir/learn`、`GET /api/speakers/{id}/ir/last`
- 大模型与语音识别：`POST /api/llm/models`、`POST /api/llm/test`、`POST /api/asr/models`、`POST /api/ha/test`
- 音乐与 MCP：`GET|POST /api/speakers/{id}/music`、`POST /api/music/rescan`、`GET /api/mcp/tools`、`POST /api/mcp/refresh`
- 固件与 OTA：`POST /api/speakers/{id}/ota_hook`、`GET /api/ota/status`、`GET /api/ota/check?model=LX06`、`POST /api/ota/build`、`POST /api/ota/upload`、`POST /api/ota/repack`、`GET /api/ota/hook-script`、`GET /api/ota/builds/{id}/{file}`

---

## 外部上游仓库与致谢

本项目在固件补丁/刷机与音箱端 AirPlay 构建中使用了以下外部开源项目，完整版本、许可证及本仓库补丁明细请参阅 [THIRD_PARTY.md](THIRD_PARTY.md)：

- **[stevenjoezhang/xiaoai-agent](https://github.com/stevenjoezhang/xiaoai-agent)** & **[idootop/open-xiaoai](https://github.com/idootop/open-xiaoai)**（LGPL-3.0）：提供 `firmware/patcher` 与 `firmware/flash-tool` 基础框架。
- **[csftech/Xiaomi-OpenWrt-firmware-toolkit](https://github.com/csftech/Xiaomi-OpenWrt-firmware-toolkit)**（MIT）：参考其小米 HDR1 `.bin` 固件头格式规范，已以纯 Rust 重写内置于 `hub/src/firmware.rs`。
- **[mikebrady/shairport-sync](https://github.com/mikebrady/shairport-sync)**（4.3.7）及其静态依赖 **mbedtls**（2.28.10）、**libconfig**（1.7.3）、**popt**（1.19）、**alsa-lib**（1.2.12）：用于交叉编译音箱端轻量 C 版 AirPlay 1 接收器。
