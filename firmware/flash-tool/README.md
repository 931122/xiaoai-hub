# Amlogic USB 刷机工具（macOS，`firmware/flash-tool`）

本工具基于 [@khadas/utils](https://github.com/khadas/utils/tree/master/aml-flash-tool) 与 [@numbqq](https://github.com/numbqq) 提供的 macOS `update` 二进制，由上游 [open-xiaoai](https://github.com/idootop/open-xiaoai) / [xiaoai-agent](https://github.com/stevenjoezhang/xiaoai-agent) 整理封装。

> 刷机存在风险，请务必使用支持数据传输的 USB 线，并优先刷写 `boot0` / `system0`，保留 `boot1` / `system1` 作为原厂应急回退系统。

## 安装依赖

```bash
brew install libusb-compat
```

## 使用步骤

```bash
cd firmware/flash-tool
chmod +x ./flash

# 1. 连接设备（先拔掉音箱电源，执行命令后立即重新插电）
./flash connect

# 2. 设置 uboot 启动等待时长与启动分区
./flash delay 15
./flash switch boot0

# 3. 刷入配套内核与补丁 rootfs（跨版本刷机请务必成对刷入 boot0 与 system0）
./flash system boot0 /path/to/boot.img.encrypt
./flash system system0 /path/to/root-patched.squashfs
```

刷写完成后拔掉数据线并重新插电开机即可通过 SSH 登录音箱。若无法启动，可执行 `./flash switch boot1` 切回原厂系统。
