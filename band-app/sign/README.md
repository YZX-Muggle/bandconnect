# 签名证书

release 构建需要本目录下存在：

- `private.pem`：签名私钥
- `certificate.pem`：签名证书

本仓库不包含任何签名私钥或证书。请使用你自己的快应用签名材料，
或参考快应用官方文档生成。`.gitignore` 已默认忽略本目录下的 `*.pem`。
