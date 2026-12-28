# Miniserial

适用于 Ubuntu 22.04 的原生串口工作台。界面使用 GTK 3，交互终端使用 VTE，串口、发送队列和持续日志由 Rust 实现。串口收发与磁盘写入分别在工作线程运行，界面按批次更新。

## 安装与启动

在 Ubuntu 22.04（x86-64）上，从 [GitHub Releases](https://github.com/youchuanhuashui001/miniserial/releases) 下载最新的 `miniserial_*_amd64.deb`。在下载目录运行以下命令，APT 会安装软件包声明的运行库。

```sh
sudo apt install ./miniserial_0.2.2_amd64.deb
```

将示例包名改为实际下载的文件名。安装后，在 Ubuntu 的应用菜单中搜索并点击 **Miniserial** 图标即可打开。

也可以在终端运行 `miniserial`。首次启动时可指定设备并立即连接，或只用 `--baud` 预填波特率。

```sh
miniserial --device /dev/ttyUSB0 --baud 115200
```

串口设备节点需要当前用户拥有读写权限，Ubuntu 上通常由 `dialout` 组授予。可直接输入设备路径，重连时优先使用稳定的 `/dev/serial/by-id/…` 路径。

## GitHub 构建与发布

Actions 的 **Build Ubuntu 22.04 release** 工作流在 Ubuntu 22.04 容器中测试、构建并打包。手动点击 **Run workflow** 后，可以在当次运行的 **Artifacts** 下载测试包。推送与 `Cargo.toml` 版本一致的标签（例如 `v0.2.2`）后，工作流会自动把包放进对应的 GitHub Release。

### 本地源码开发

使用 Rustup 管理工具链，Cargo 会读取项目的 `rust-toolchain.toml`。日常调试使用开发构建。

```sh
sudo apt install build-essential pkg-config libgtk-3-dev libvte-2.91-dev
cargo run --locked
cargo test --locked
```

## 串口操作

- 支持自定义波特率、数据位、校验、停止位、RTS/CTS 或 XON/XOFF 流控，以及 DTR、RTS、BREAK 和可选断线重连。特殊配置取决于 Linux 串口驱动和硬件，界面会显示驱动拒绝的配置。DSR/DTR 自动流控不在 Linux TTY 接口的支持范围内。
- 默认进入交互式 ANSI/VT100 终端。文本、HEX 视图可以显示独立时间戳和收发方向。支持查找、复制、导出、暂停和清空。
- 支持 UTF-8、ASCII、GBK，提供文本、HEX、定时发送、行尾设置、流式文件发送和发送历史。Ctrl+Enter 发送成功后清空对应的输入内容。
- 快捷命令可以分组、新建、编辑、发送及导入导出 JSON。可直接导入网页原型导出的命令库。配置和发送历史保存在 `${XDG_CONFIG_HOME:-~/.config}/miniserial/`。

## 持续日志

连接串口后自动开始记录，默认写入 `~/miniserial-logs/`。点击「日志记录中」可以查看文件和写入进度。使用日志对话框停止记录后，可以修改目录和单文件大小，再重新开始。

日志保持原有 JSON Lines 格式，每条包含时间戳、方向、序号、文本和完整原始字节的十六进制表示。文件按日期或大小轮转，默认单文件 100 MiB，目录总保留上限 300 MiB。清理从最旧的已关闭 Miniserial 日志开始，保护正在写入的文件。

界面中的近期记录按 10,000 条和 8 MiB 双重限制保留，VTE 回滚也有独立的 10,000 行上限。暂停、搜索、切换视图和清空界面可以与录制同时进行。连接或重连时关闭窗口，程序会继续在后台运行。再次点击应用图标或运行 `miniserial` 可恢复窗口，点击「退出」或发送 SIGTERM 会先断开设备并尝试写完队列。磁盘积压超过限制时，程序会中断串口收发以保留已接收的待写数据。

## 验证

自动测试覆盖 Linux 伪终端双向字节收发、旧命令库兼容、GBK 编码和日志轮转。真实 USB 串口的控制线、特殊配置及长时间吞吐量需要结合硬件验证。
