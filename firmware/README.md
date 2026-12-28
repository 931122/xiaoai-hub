# 小爱音箱 Pro（LX06 / OH2P）固件解包、补丁与刷机指南

本目录整合了基于上游 [open-xiaoai](https://github.com/idootop/open-xiaoai) / [xiaoai-agent](https://github.com/stevenjoezhang/xiaoai-agent)（LGPL-3.0，见 `LICENSE-LGPL-3.0`）增强后的固件解包、补丁、重打包与 USB 刷机工具，已同时适配 **LX06（小爱音箱 Pro）** 与 **OH2P（Xiaomi 智能音箱 Pro）**。

> 刷机存在风险，请务必确认数据线支持数据传输，且始终优先刷入 `system0`/`boot0`，保留 `system1`/`boot1` 作为原厂应急回退系统。

## 补丁内容说明（`patcher/patches/`）

1. `01-ssh.patch`：启用 Dropbear SSH 服务。
2. `02-login.patch`：写入自定义 `root` 密码哈希（由 `SSH_PASSWORD` 生成，默认 `open-xiaoai`）。
3. `03-ota.patch`：**OTA 安全锁 + 钩子机制**。默认不存在 `/data/ota-hook.sh` 时拦截原厂 OTA，避免静默更新丢失 SSH；启用 `/data/ota-hook.sh` 后，升级流程会自动把官方 `.bin` 交给 `xiaoai-hub` 补丁重打包并校验 SHA256 后再写入非活动分区。
4. `04-start.patch`：在 `/etc/rc.local` 中增加开机自启钩子 `[ -f "/data/init.sh" ] && sh /data/init.sh >/dev/null 2>&1 &`。

## 一、获取并重打包补丁固件

### 方式 A：通过 `xiaoai-hub` Web 控制台（推荐）

启动 `hub` 服务后访问 `http://127.0.0.1:8080`，切换到「固件与 OTA」页面：
1. 选择机型 `LX06` 或 `OH2P`，点击「查询最新版本」并点击「下载并重打包」（或上传本地已下载的官方 `.bin`）。
2. 等待打包完成后，在下方产物列表中下载 `root-patched.squashfs` 和配套 `boot.img.encrypt`（或 `boot.img`）。

### 方式 B：命令行直接解包打补丁

只需安装 `squashfs-tools`（`unsquashfs`/`mksquashfs`）与 `patch`（**无需 Node.js、无需 Python 3、无需 OpenSSL CLI**），由已编译的 `xiaoai-hub` 内置 `fw` 子命令完成全部解包、密码哈希与下载：

```bash
# 如尚未编译，先构建 xiaoai-hub（或直接下载 Release 预编译二进制）
cd hub && cargo build --release && cd ..

cd firmware/patcher
cp .env.example .env    # 修改 SSH_PASSWORD 为你的自定义密码

# 方式 B1：对已有官方 .bin 直接解包、应用补丁并重打包
../hub/target/release/xiaoai-hub fw repack /path/to/mico_all_xxx.bin
# 或直接执行：bash src/repack-ota.sh /path/to/mico_all_xxx.bin

# 方式 B2：免小米账号一键拉取官方最新固件并打包（LX06 或 OH2P）
MODEL=LX06 bash src/build.sh
```

产物输出在 `firmware/patcher/assets/<固件名>/`：
- `root-patched.squashfs`（带补丁的根文件系统，自动校验密码哈希与 40 MB 分区上限）
- `boot.img.encrypt` 或 `boot.img`（配套内核；**首次跨版本刷机务必与 rootfs 成对刷入对应的 `boot0`/`system0`**，否则可能出现内核模块不匹配）

## 二、USB 刷机步骤（以 macOS `flash-tool` 为例）

Windows 用户可下载 Amlogic Flash Tool 并参照 `update.exe` 同名命令操作；macOS 直接使用本目录自带的 `flash-tool/`：

```bash
cd firmware/flash-tool

# 1. 拔掉音箱电源，用带数据传输功能的 Type-C / Micro-USB 线连接电脑，执行后重新通电
./flash connect

# 2. 设置 uboot 启动延时与目标槽位（保留 boot1/system1 为原厂回退）
./flash delay 15
./flash switch boot0

# 3. 刷入配套内核与补丁 rootfs（若与原机同版本仅刷 system0 亦可，跨版本务必成对刷入 boot0）
./flash system boot0 /path/to/boot.img.encrypt
./flash system system0 /path/to/root-patched.squashfs
```

刷入完成后拔掉数据线并重新上电，即可通过 SSH 连接音箱：

```bash
ssh -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@<音箱IP>
```

## 三、回退原厂系统

双分区设计下 `boot1` / `system1` 仍为原厂系统。如需切回原厂：

```sh
# 音箱 SSH 中执行
fw_env -s boot_part boot1 && reboot
```

或在 USB 刷机模式执行 `./flash switch boot1`。

## 四、后续免拆机 OTA 升级

已刷入本仓库补丁固件的音箱，后续小米发布新版本固件时无需再插 USB 刷机：
1. 在 `xiaoai-hub` 运行状态下，通过 SSH 在音箱上开启 OTA 钩子：
   ```sh
   /data/init.sh ota-hook enable http://<Hub局域网IP>:8080
   ```
2. 触发原厂 OTA 或把新官方 `.bin` 传到 `/tmp` 后执行 `flash.sh /tmp/mico_all_xxx.bin`；音箱会自动把 `.bin` 发给 `xiaoai-hub` 完成解包、打补丁与重打包，并核对 SHA256 后写入非活动分区并切换槽位重启。
3. 升级完毕后执行 `/data/init.sh ota-hook disable` 重新锁定原厂静默更新。
