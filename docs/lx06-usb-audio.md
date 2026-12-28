# LX06 USB Audio Class 2.0 支持说明

- 目标设备：LX06（小爱音箱 Pro，ROM `1.94.41`，AArch64 kernel `4.9.61`，6 麦阵列）
- 参考设备：OH2P（Xiaomi 智能音箱 Pro，ROM `1.62.41`，原生内置 UAC2，3 麦阵列）
- 功能：让 LX06 通过 USB 枚举为双向 UAC2 声卡（`card 1 [UAC2Gadget]`），PC 可直接播放到 LX06 音箱，也可以从 LX06 录制经过原生 **6 麦阵列降噪处理**的音频，同时与 `libxiaoai_bridge.so`、`libir_fix.so`、`shairport-sync`（AirPlay 1）无缝共存。

## 1. 数据流架构

```text
PC 播放 -> UAC2 Gadget (48k stereo) -> OH2P usb daemon (CaptureUsbDown) -> LX06 ALSA default 扬声器

LX06 6 mic + 2 ref (hw:0,3, 8ch S16_LE 48k)
  -> 原生 mipns-xiaomi / libxaudio_engine / libmdspeech (6-mic 降噪增强)
  -> 处理后 16k 单声道 S16 音频 (mipns_audio_data_cb)
  -> /tmp/mico-voip-audio.fifo (由 libusbvoip.so 透明重定向)
  -> /tmp/dsp_to_usb.fifo
  -> usb daemon pcm.usb_up (ALSA plug: 16k mono -> 48k stereo)
  -> UAC2 Gadget -> PC 录音
```

## 2. 硬件麦克风对比（实机验证）

| 项目 | LX06 | OH2P |
| --- | --- | --- |
| `hw:0,3` 采集通道 | 8 通道（48kHz） | 4 通道（48kHz） |
| 物理麦克风数 | **6 麦**（ch 0–5） | **3 麦**（ch 0–2） |
| 回声消除参考通道 | 2 路（ch 6–7） | 1 路（ch 3） |
| 原生语音栈 | `libxaudio_engine.so` + `libmdspeech.so`（`mic_num = 6`） | 新版 VPM `flexkws.json5`（`channel_num = 4`） |

因此 LX06 保留自身 6 麦原生语音栈，仅借用 OH2P 兼容的 UAC2 内核模块与 `usb` 守护进程，避免降级成 OH2P 的 3 麦模型。

## 3. 仓库内组件清单（`speaker/usb-audio/`）

| 文件 | 大小 | 说明 |
| --- | --- | --- |
| `f_uac2.ko` | 47 KB | AArch64 Linux 4.9.61 UAC2 Gadget 内核模块（源码在 `f_uac2/`，含 OH2P 混音器音量/静音控制与 `STREAM_STATE` uevent 补丁） |
| `usb` | 50 KB | OH2P 原厂 UAC2 音频守护进程（ARMv7 ELF，监听 uevent、桥接 `CaptureUsbDown` / `usb_up` 与 `pnshelper event_notify`） |
| `libusbvoip.c` / `libusbvoip.so` | 3.2 KB | `LD_PRELOAD` 重定向库（Zig 交叉编译），仅当 `/tmp/dsp_to_usb.fifo` 存在时将 `/tmp/mico-voip-audio.fifo` 重定向到 USB FIFO |
| `asound.conf` | 2.2 KB | LX06 原生 ALSA 配置 + `pcm.usb_up` / `pcm.CaptureUsbDown` 定义 |
| `setusbconfig` | 5.4 KB | USB Gadget configfs 初始化脚本（UDC `ff400000.dwc2_a`） |
| `usb_audio.sh` | 5.9 KB | 独立启停、状态检测与 `/etc/init.d/pns` 动态 overlay 脚本 |
| `build.sh` | 1.1 KB | 通过 Zig 重新交叉编译 `libusbvoip.so` 并校验全部资产 |

## 4. 部署与集成方式

1. **刷机 / OTA 固件内置（推荐，与 OH2P 原厂目录结构完全一致）**：`firmware/patcher/patches/LX06/05-usb-audio.sh` 在打包 LX06 固件时按 OH2P/OpenWrt 原生布局写入 rootfs（`OH2P` 固件自动跳过）：
   - `/lib/modules/4.9.61/f_uac2.ko` + `/etc/modules.d/35-f-uac2`（开机 `kmodloader` 自动加载）
   - `/bin/setusbconfig` + `/etc/init.d/adbd`（`S50adbd` 开机拉起 `/bin/setusbconfig boot &`）
   - `/usr/bin/usb` + `/etc/init.d/usb` + `/etc/rc.d/S97usb`（原生 `procd` 托管 + 崩溃自动 `respawn`）
   - `/usr/lib/libusbvoip.so` + `/etc/init.d/pns`（`mipns-xiaomi` 启动时加载 6 麦桥接库）
   - `/etc/asound.conf` 与 `/etc/asound.conf.dts`（直接追加 `pcm.usb_up` / `pcm.CaptureUsbDown`，保留 DTS 路由且无需 bind-mount）
2. **运行时部署（未重刷老 rootfs 的免刷机兼容方案）**：执行 `./speaker/deploy.sh <LX06_IP>` 自动检测目标机型与 rootfs：若 rootfs 已内置同版本 USB Audio 则自动跳过拷贝（零占用 `/data`）；若为未重刷的老 rootfs 则自动热部署到 `/data/xiaoai/usb-audio/` 并由 `/data/init.sh` 托管（`OH2P` 自动跳过）。
3. **GitHub Release 产物**：`xiaoai-speaker-armv7-lx06-oh2p.tar.gz` 已同步包含 `usb-audio/` 目录。

## 5. 音箱端常用命令（LX06）

```sh
/data/init.sh usb-audio status    # 查看 f_uac2 模块、UDC、usb 守护进程与 6-mic 预加载状态
/data/init.sh usb-audio disable   # 禁用 USB 音频并恢复原厂 ALSA / mipns
/data/init.sh usb-audio enable    # 重新启用 USB 音频
/data/init.sh usb-audio restart   # 重启 USB 音频守护进程
```
