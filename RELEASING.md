# WeShell 发布说明

WeShell 托管在公开仓库 `MikoYeah/WeShell`。

流程：**修改 `Cargo.toml` 版本号 → 打版本标签 `v*` → GitHub Actions 自动构建四端产物并发布到 `MikoYeah/WeShell` Releases → 客户端检测到更新。**

## 发版步骤

```sh
# 1) 先把 Cargo.toml 的 version 改成新版本号并提交（标签必须与它一致，CI 会校验）
# 2) 打标签并推送
git tag v0.1.0
git push origin v0.1.0
```

CI 会自动构建以下产物并生成 `SHA256SUMS.txt`：
- macOS：`WeShell-macos-arm64.dmg`、`WeShell-macos-x64.dmg`（以及自更新用 `weshell-macos-*.tar.gz`）
- Windows：`WeShell-windows-x64.exe`（以及 `weshell-windows-x64.zip`）
- Linux：`weshell-linux-amd64.deb`（以及 `weshell-linux-x64.tar.gz`）

## 安全边界

- 检查与下载全程走 GitHub HTTPS；资产 SHA-256 用 Release API 的 `digest`（回退到随包的 `SHA256SUMS.txt`）校验，对不上就删掉下载文件、绝不替换。
- 替换升级时旧二进制保留为 `.bak`，替换失败自动回滚。
