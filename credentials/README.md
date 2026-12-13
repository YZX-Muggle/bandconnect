# 凭据与密钥说明

本仓库**不包含任何真实凭据、私钥或证书**，也不包含已构建产物。

## 1. 手环端签名（构建前自行准备）

`aiot build/release` 会读取 `band-app/sign/` 下的签名材料：

| 文件 | 用途 |
|------|------|
| `band-app/sign/private.pem` | 快应用签名私钥（**严禁提交**） |
| `band-app/sign/certificate.pem` | 签名证书 |

请使用你自己的快应用签名材料，或参考快应用官方文档生成。
`.gitignore` 已默认忽略 `band-app/sign/*.pem`。

## 2. 电脑端认证配置（AuthKey / secret）

| 文件 | 说明 |
|------|------|
| `credentials/pc-direct-config.example.json` | 空白模板（authkey / secret 均为空） |

- 将模板复制为 `pc-direct-config.json`，放到 exe 同目录后填写。
- `authkey` 为手环专属的 16 字节 hex；换手环必须重新获取。
- `secret` 必须与手环端 `band-app/src/pages/index/index.ux` 中的 `CONFIG.secret` 一致；留空表示不校验。
- 填好的 `pc-direct-config.json` 已在 `.gitignore` 中忽略，不要提交。

## 3. 其他说明

- 历史归档、手机中继方案、旧版签名副本与第三方 SDK 均不包含在公开版本中。
- 若曾把真实密钥提交进 Git 历史，请立即更换密钥，并清理仓库历史。
