# WeShell

**原生 GPU 加速的 SSH、SFTP 与终端客户端——纯 Rust，零 Electron。**

[English](README.md) · [简体中文](README.zh-CN.md)

![WeShell](assets/screenshot.png)

WeShell 基于 [GPUI](https://www.gpui.rs/)（Zed 编辑器同款 GPU UI 框架）、`alacritty_terminal` 与 `russh` 构建。启动快、内存占用低、滚动丝滑，同时把通常需要三个软件才能凑齐的协议和工作流装进一个窗口。

## 为什么选 WeShell

| | WeShell | Electron 类 SSH 客户端 | 传统终端 + ssh |
|---|---|---|---|
| 启动 / 内存 | 原生 Rust，GPU 渲染 | Chromium 运行时沉重 | 快，但没有主机管理 |
| SSH + SFTP + 本地终端 | 一个窗口全搞定 | 不一定 | 要开多个工具 |
| ProxyJump / 端口转发 | 内置（`-L` / `-R` / `-D`） | 看情况 | 手敲参数 |
| Telnet / Mosh / 串口 | 内置 | 罕见 | 另装工具 |
| 分屏 + 广播输入 | 拖拽标签分屏 | 罕见 | 依赖 tmux |
| 屏幕共享隐私脱敏 | 一键开启 | 无 | 无 |

## 功能亮点

- **纯 Rust + GPU 界面**——GPUI（Metal / Vulkan / DirectX）+ `alacritty_terminal`，没有 Electron，没有 WebView。
- **SSH 做扎实**——密码、私钥、SSH Agent、多跳 **ProxyJump**、指数退避自动重连、**端口转发**（本地 `-L`、远程 `-R`、动态 SOCKS5 `-D`）。
- **不止 SSH**——原生 **Telnet**、抗漫游的 **Mosh**、**串口**（`/dev/cu.*`、`/dev/ttyUSB*`、`COM*`，自定义波特率），嵌入式和网络工程都能用。
- **分屏与广播**——拖拽标签左右/上下分屏，命令可广播到所有分屏或已连接标签。
- **SFTP 文件管理**——浏览、上传/下载（实时速度与 ETA、暂停/取消），**一键编辑远程文件**：本地编辑器打开，保存自动回传。
- **服务器实时监控**——CPU、内存、磁盘、网络状态就在终端旁边。
- **隐私与同步**——一键遮蔽 IP/主机名方便屏幕共享；AES-256-GCM 加密配置包导出/导入。
- **终端细节**——本地 PTY、完整中文输入法组合、捏合/键盘缩放字体、关键词高亮、持久化**命令片段**、会话日志、`~/.ssh/config` 导入。
- **安全更新**——检查 GitHub Releases、SHA-256 校验、保留 `.bak` 回滚。

## 下载

**macOS**（Apple Silicon 与 Intel `.dmg`）、**Windows**（`.exe`）、**Linux**（`.deb`）安装包在 [Releases](https://github.com/MikoYeah/WeShell/releases) 页面。

## 开发

```sh
cargo run              # 调试运行
cargo test             # 单元测试
cargo build --release  # 发布构建
```

发布流程见 [RELEASING.md](RELEASING.md)。

## 许可证

WeShell 采用 [GNU General Public License v3.0](LICENSE)（GPL-3.0-only）许可证。

2026-12-18 之前发布的版本曾以 MIT 许可证提供，该授权对那些版本继续有效；自本次变更起，项目以 GPL-3.0-only 分发。

欢迎贡献代码，贡献将按我们的[贡献者许可协议（CLA）](CLA.md)接受，详见 [CONTRIBUTING.md](CONTRIBUTING.md)。

