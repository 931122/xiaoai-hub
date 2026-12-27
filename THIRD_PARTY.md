# 第三方上游仓库与许可证说明

本项目在固件解包/打补丁/刷机与音箱端 AirPlay 接收器构建中复用或引用了以下外部开源项目，特此列出上游来源、版本、许可证与本仓库所做的修改。

## 1. 纳入仓库源码的上游组件

| 组件目录 | 上游仓库 | 参考版本/提交 | 许可证 | 本仓库改动说明 |
| --- | --- | --- | --- | --- |
| `firmware/patcher/`、`firmware/flash-tool/`、`firmware/images/`、`firmware/README.md` | [stevenjoezhang/xiaoai-agent](https://github.com/stevenjoezhang/xiaoai-agent)（衍生自 [idootop/open-xiaoai](https://github.com/idootop/open-xiaoai)） | `27900d9` | LGPL-3.0（见 `firmware/LICENSE-LGPL-3.0`） | 1. 改进 `patches/03-ota.patch`：将硬编码禁用改为 `/data/ota-hook.sh` 钩子机制（未安装钩子时自动拦截原厂 OTA，安装后经 Hub 自动重打包补丁固件再写入非活动槽位）；<br>2. 新增 `src/repack-ota.sh` 支持自动化解包、打补丁与重打包并输出配套 `boot.img(.encrypt)`；<br>3. `src/ota.ts`、`src/squashfs.sh` 扩展同时支持 `LX06` 与 `OH2P`；<br>4. 集成进 `hub/src/ota.rs`，支持通过 Web 控制台与音箱钩子在线调用。 |
| `firmware/patcher/src/extract.py` | [csftech/Xiaomi-OpenWrt-firmware-toolkit](https://github.com/csftech/Xiaomi-OpenWrt-firmware-toolkit) | 内嵌版本 | MIT | 保持原实现，用于解析小米 `.bin` 固件头、CRC32/MD5 校验与分段解包。 |

## 2. 构建时按固定版本拉取的上游源码（不入库）

执行 `speaker/airplay/build.sh` 时会自动克隆以下固定标签源码到 `speaker/airplay/src/`（已在 `.gitignore` 中忽略）并静态交叉编译为 ARMv7 单二进制：

| 上游组件 | 上游仓库 | 锁定标签 | 许可证 | 本仓库构建时补丁 |
| --- | --- | --- | --- | --- |
| `shairport-sync` | [mikebrady/shairport-sync](https://github.com/mikebrady/shairport-sync) | `4.3.7` | MIT / GPL / BSD（详见上游 `LICENSES`） | 构建脚本自动修复上游 4.3.7 两处缺陷：<br>1. `mdns_dns_sd.c`：`malloc(length)` 后 `stpcpy()` 写入尾部 `\0` 越界 1 字节导致 glibc 堆损坏（改为 `malloc((length + 1) * sizeof(char))`）；<br>2. `mdns.c`：`warn("%s mDNS backend not found")` 缺少格式化参数 `config.mdns_name`。 |
| `mbedtls` | [Mbed-TLS/mbedtls](https://github.com/Mbed-TLS/mbedtls) | `v2.28.10` | Apache-2.0 | 无源码改动，静态链接以同时兼容 LX06 与未自带 `libmbedtls` 的 OH2P。 |
| `libconfig` | [hyperrealm/libconfig](https://github.com/hyperrealm/libconfig) | `v1.7.3` | LGPL-2.1 | 无源码改动，静态链接。 |
| `popt` | [rpm-software-management/popt](https://github.com/rpm-software-management/popt) | `popt-1.19-release` | MIT | 无源码改动，静态链接。 |
| `alsa-lib` | [alsa-project/alsa-lib](https://github.com/alsa-project/alsa-lib) | `v1.2.12` | LGPL-2.1 | 仅用于生成编译期头文件，运行时动态链接音箱自带 `/usr/lib/libasound.so.2`。 |

## 3. 交叉编译工具链与语言依赖

- **Zig**（[ziglang/zig](https://github.com/ziglang/zig)，MIT，推荐 `0.14.0`）：用于 macOS 上零配置交叉编译 ARMv7（`arm-linux-gnueabihf.2.25`, Cortex-A7）音箱二进制与 Linux musl 服务端二进制。
- **Rust Crates**：详见 `hub/Cargo.toml` 与 `hub/Cargo.lock`（`tokio`、`axum`、`reqwest`、`serde`、`tokio-tungstenite` 等）。
- **Node.js 依赖**：详见 `firmware/patcher/package.json`（仅命令行调用 `@mi-gpt/miot` 登录小米账号下载旧版固件时使用；通过 Hub Web 控制台查询和打包官方最新固件无需 Node 第三方依赖）。

## 4. 版权与合规提醒

- 本仓库**不包含**任何小米官方固件 `.bin` 镜像、解包后的系统文件或个人密钥/密码（相关路径均已加入 `.gitignore`）。
- 基于 `firmware/`（LGPL-3.0）二次分发时，请保留 `firmware/LICENSE-LGPL-3.0` 及本说明文件。
