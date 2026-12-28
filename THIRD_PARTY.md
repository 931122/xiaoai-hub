# 第三方上游仓库与许可证说明

本项目在固件解包/打补丁/刷机与音箱端 AirPlay 接收器构建中复用或引用了以下外部开源项目，特此列出上游来源、版本、许可证与本仓库所做的修改。

## 1. 纳入仓库源码的上游组件

| 组件目录 | 上游仓库 | 参考版本/提交 | 许可证 | 本仓库改动说明 |
| --- | --- | --- | --- | --- |
| `firmware/patcher/`、`firmware/flash-tool/`、`firmware/images/`、`firmware/README.md` | [stevenjoezhang/xiaoai-agent](https://github.com/stevenjoezhang/xiaoai-agent)（衍生自 [idootop/open-xiaoai](https://github.com/idootop/open-xiaoai)） | `27900d9` | LGPL-3.0（见 `firmware/LICENSE-LGPL-3.0`） | 1. 改进 `patches/03-ota.patch`：将硬编码禁用改为 `/data/ota-hook.sh` 钩子机制（未安装钩子时自动拦截原厂 OTA，安装后经 Hub 自动重打包补丁固件再写入非活动槽位）；<br>2. 新增 `src/repack-ota.sh` 与 `patches/LX06/05-usb-audio.sh` 支持自动化解包、打补丁（含 LX06 原生目录结构 UAC2）与重打包；<br>3. 将原 Node.js（`ota.ts`/`ssh-password.mjs`）与 Python（`extract.py`）逻辑全部重写为纯 Rust 内置于 `hub/src/firmware.rs`（`xiaoai-hub fw`），彻底移除 Node.js 与 Python 3 运行时依赖；<br>4. 集成进 `hub/src/ota.rs`，支持通过 Web 控制台与音箱钩子在线调用。 |
| `hub/src/firmware.rs`（HDR1 解析部分） | [csftech/Xiaomi-OpenWrt-firmware-toolkit](https://github.com/csftech/Xiaomi-OpenWrt-firmware-toolkit) | 格式规范参考 | MIT | 参考上游 `extract.py` 的小米 HDR1/HDR2 固件头与分段格式，以纯 Rust 实现验签、CRC32/MD5 校验与分段解包。 |
| `speaker/usb-audio/f_uac2/` | Linux Kernel `drivers/usb/gadget/function/f_uac2.c` | Linux `4.9.61` | GPL-2.0 | 在主线 Linux 4.9.61 UAC2 Gadget 驱动基础上加入 OH2P 兼容的混音器音量/静音控制、`c_stream_state` 与 `STREAM_STATE=on/off` uevent 上报，以适配 LX06 的 AArch64 `4.9.61` 内核。 |
| `speaker/usb-audio/usb`、`speaker/usb-audio/setusbconfig` | 小米 OH2P（ROM `1.62.41`）固件提取组件 | ROM `1.62.41` | 厂商专有二进制 | 按项目需求随仓库内置，仅用于为 LX06 补齐 UAC2 音频桥接能力（不用于商业分发）。 |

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
- **Rust Crates**：详见 `hub/Cargo.toml` 与 `hub/Cargo.lock`（`tokio`、`axum`、`reqwest`、`serde`、`tokio-tungstenite` 等）；运行时**零 Node.js、零 Python 3 依赖**。

## 4. 版权与合规提醒

- 本仓库**不包含**任何完整小米官方固件 `.bin` 镜像或个人密钥/密码（相关路径均已加入 `.gitignore`）；`speaker/usb-audio/usb` 为面向 LX06 个人折腾兼容性内置的 OH2P UAC2 音频守护进程，请勿用于商业分发。
- 基于 `firmware/`（LGPL-3.0）或 `speaker/usb-audio/f_uac2/`（GPL-2.0）二次分发时，请保留对应许可证及本说明文件。
