# 固件解包、补丁与重打包工具（`firmware/patcher`）

> 刷机有风险，操作需谨慎，请勿使用来历不明的第三方固件镜像。

本工具源自 [open-xiaoai](https://github.com/idootop/open-xiaoai) 与 [xiaoai-agent](https://github.com/stevenjoezhang/xiaoai-agent)（LGPL-3.0，见 `../LICENSE-LGPL-3.0`），已扩展支持 **LX06（小爱音箱 Pro）** 与 **OH2P（Xiaomi 智能音箱 Pro）**，并与本仓库 `hub` 服务无缝联动。

## 应用的补丁（`patches/`）

- `01-ssh.patch`：开启固化 Dropbear SSH 服务
- `02-login.patch`：写入自定义 `root` 密码哈希（读取 `SSH_PASSWORD`，默认 `open-xiaoai`）
- `03-ota.patch`：OTA 安全锁 + `/data/ota-hook.sh` 钩子（默认未创建钩子时安全拦截原厂静默升级；启用钩子后由 `xiaoai-hub` 自动重打包补丁固件并校验 SHA256 后刷入非活动槽位）
- `04-start.patch`：在 `/etc/rc.local` 中添加开机自启入口 `/data/init.sh`

## 使用方法

### 方式一：通过 `xiaoai-hub` Web 控制台（推荐）

启动 `hub` 后访问 `http://127.0.0.1:8080` ->「固件与 OTA」，可免小米账号直接查询 `LX06` / `OH2P` 官方最新固件并一键下载重打包，或上传本地 `.bin` 文件在线重打包。

### 方式二：命令行对任意官方 `.bin` 重打包

依赖：`python3`、`squashfs-tools`（macOS 执行 `brew install squashfs`）、`node`（20.12+）、`patch`、`openssl`。

```bash
cd firmware/patcher
cp .env.example .env   # 设置 SSH_PASSWORD

# 直接解包、打补丁并重打包指定官方 .bin
bash src/repack-ota.sh /path/to/mico_all_xxx.bin

# 运行密码哈希与镜像校验单测
npm test
```

打包完成后，产物输出到 `assets/<固件名>/`：
- `root-patched.squashfs`（已校验 root 密码哈希与 40 MB 分区上限）
- `boot.img.encrypt` 或 `boot.img`（配套内核文件，跨版本 USB 刷机时请与 `root-patched.squashfs` 成对刷入）

### 方式三：通过小米账号拉取当前设备同版本固件并打包

```bash
cd firmware/patcher
cp .env.example .env   # 填写 MI_USER / MI_PASS / MI_DID / SSH_PASSWORD
npm install
npm run build
```
