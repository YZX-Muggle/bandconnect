# 小米手环 9 PC 直连遥控器

> [!WARNING]
> 本项目仍在持续开发中，功能、协议与配置可能随时调整，尚未达到稳定可用状态。请勿用于生产环境或关键场景。

用小米手环 9 直接控制 Windows 电脑（音量、睡眠、关机、ClassIsland 通知等），**全程不走手机 APP 中继**，纯 BLE 直连。

## 项目目的

- 手环端跑一个 Vela 快应用，按键后通过小米 ThirdpartyApp 协议把命令发给电脑
- PC 端用 Rust + egui 写一个常驻程序，通过 BLE 直连手环、完成 AuthKey 认证、解析命令并执行（调音量/睡眠/关机/调用 ClassIsland 自动化）
- 不依赖手机、不依赖小米运动 APP，电脑开机即用

## 架构

```
手环快应用 (band-app, Vela)
    │  interconnect.send({data: {type: 'key', key, id, secret}})
    ▼
小米 BLE 协议 (fe95 服务, ThirdpartyApp type=20)
    │  SEND_WEAR_MESSAGE (id=9)
    ▼
PC 端 (pc-direct, Rust + egui + bluest)
    │  AuthKey 握手 / 协议解析
    ▼
Windows API (Core Audio / SetSuspendState / shutdown / ClassIsland HTTP)
```

### 关键协议细节

- BLE 服务 UUID：`0000fe95-0000-1000-8000-00805f9b34fb`
- 写特征：`0000005f-...`，通知特征：`0000005e-...`
- ThirdpartyApp 协议帧 `type=20`，子命令：
  - `REQUEST_PHONE_APP_STATUS (6)` / `SYNC_PHONE_APP_STATUS (7)`：手环问"手机上装了这个快应用吗？"，PC 回包名+签名指纹即认领成功
  - `SEND_WEAR_MESSAGE (9)`：手环发给 PC 的 JSON 消息
  - `LAUNCH_APP (4)`：PC 主动拉起手环上的快应用
- 加密：小米自定义 AES-EAX 加密，AuthKey 是 16 字节 hex

## 目录结构

```
bandconnect/
├── README.md              # 本文档
├── LICENSE                # AGPL-3.0 许可证全文
├── NOTICE                 # 第三方组件署名
├── pc-direct/             # ★ 主线① Win10/11 电脑端（Rust + egui + bluest）
├── band-app/              # ★ 主线② 手环端 Vela 快应用
├── credentials/           # 凭据说明与空白配置模板（不含真实值）
└── docs-ref/ab-modules/   # AGPL-3.0 协议库（corelib / pb / vivo_msgpack）
```

> 公开版本不包含历史归档（`_archive/`）、小米 SDK/AAR/PDF 等第三方资料、
> 预编译产物（`dist/`、`*.rpk`）以及签名私钥/证书。


### PC 端关键文件

| 文件 | 作用 |
|------|------|
| `pc-direct/src/main.rs` | egui GUI、配置持久化、命令分发 |
| `pc-direct/src/bg.rs` | 后台线程：BLE 扫描/连接、AuthKey、协议收发、ThirdpartyApp 认领与拉起 |
| `pc-direct/src/actions.rs` | 命令执行：音量（Core Audio）、睡眠、关机、ClassIsland |
| `pc-direct/src/model.rs` | 前后台消息枚举 |

### 手环端关键文件

| 文件 | 作用 |
|------|------|
| `band-app/src/manifest.json` | 包名、版本、权限声明 |
| `band-app/src/pages/index/index.ux` | 主界面：按键、连接诊断、命令发送 |

## 构建

### PC 端

```powershell
$env:PATH="C:\mingw\bin;$env:PATH"   # GNU 工具链需要 dlltool.exe，否则报 "program not found"
$env:CARGO_TARGET_DIR="D:\rust-target\pc-direct"
cargo +stable-x86_64-pc-windows-gnu build -j 4
```

产物：`D:\rust-target\pc-direct\debug\pc-direct.exe`

> exe 正在运行时无法覆盖同名产物（`拒绝访问`），先关闭程序或改名旧 exe 再构建。

运行环境：Windows 10 及以上。Rust 1.78+ 的 Windows 目标基线已提升到 Win10，产物会直接导入
`WaitOnAddress` / `GetSystemTimePreciseAsFileTime` 等 Win8+ API。若要支持 Windows 7，需用 nightly
的 `x86_64-win7-windows-gnu` 目标配合 `-Zbuild-std` 重建标准库，并且显卡驱动需支持 OpenGL 3.3。

命令行安装模式（自动连接手环并安装最新 rpk）：

```powershell
pc-direct.exe --install
```

### 手环端

```powershell
cd band-app
npm run release
```

产物：`band-app\dist\com.band.pccontrol.release.<版本>.rpk`

## 配置

PC 端配置文件：`pc-direct-config.json`（与 exe 同目录）

```json
{
  "authkey": "手环的 AuthKey（16 字节 hex）",
  "secret": "与手环端 CONFIG.secret 一致的访问密钥（请勿提交真实值）",
  "ci_automation_id": "ClassIsland 自动化 ID",
  "volume_step": 0.08
}
```

- `authkey`：手环的认证密钥，需从手环获取
- `secret`：访问密钥，必须与手环端 `index.ux` 中 `CONFIG.secret` 一致；留空表示不校验
- `volume_step`：每次按键的音量变化量（0.01 ~ 0.5）

凭据说明见 `credentials/README.md`。仓库不包含任何真实 AuthKey、secret 或签名私钥。

## 当前版本

- PC 端：v1.0.0
- 手环快应用：v2.6.4 (versionCode 20，`config.designWidth = 192`)
- 包名：`com.band.pccontrol`
- 签名指纹：使用你自己的签名证书构建后生成

## 调试信息

### 手环端诊断显示

主界面底部默认只显示一行诊断摘要（`apk` / `ready`），点“诊断”展开后显示 5 行字段：

| 字段 | 含义 |
|------|------|
| `apk` | `getApkStatus()` 返回值，正常应为 `CONNECTED` |
| `ready` | `getReadyState()` 返回值（部分固件不支持此 API，可忽略） |
| `evt` | interconnect 事件：`open`/`close`/`error` |
| `send` | 最近一次 `conn.send()` 结果：`ok:key` / `fail:错误码:消息` |
| `diag` | `connect.diagnosis()` 返回的连接诊断码 |

### PC 端日志

运行时重定向 stdout 到文件：

```powershell
pc-direct.exe > pc-run.log 2>&1
```

关键日志关键字：
- `Received third-party app message`：收到手环消息
- `vol_up / vol_down / sleep / shutdown`：命令执行
- `permission denied: access denied`：Windows BLE 权限问题（见下方坑点）

## 踩过的坑

### 1. `conn.send()` 参数格式错误 → `invalid data`

**现象**：手环调用 `conn.send()` 返回 `fail:invalid data`，消息发不出去。

**根因**：`interconnect.send()` 的参数对象里，数据字段名是 **`data`（单数）**，值传 **JS 对象本身**（桥接层内部会序列化）。

```js
// 正确
conn.send({ data: { type: 'cmd', cmd: 'vol_up', secret: '...' }, success, fail })

// 错误：字段名 datas（那是官方 demo 的反例按钮）
// 错误：值传 JSON.stringify 字符串
```

### 2. `getApkStatus()` 返回字符串而非数字

**现象**：以为返回 `1` 表示已连接，实际返回字符串 `"CONNECTED"`。

**修复**：判断时兼容字符串和数字。

### 3. `IAudioEndpointVolume` 获取失败 → `0x80004002 (E_NOINTERFACE)`

**现象**：调音量时 PC 端报 `无法读取音量控制接口：不支持此接口 (0x80004002)`。

**根因**：用了 `device.cast::<IAudioEndpointVolume>()`（即 `QueryInterface`），但 Windows Core Audio API 要求通过 `IMMDevice::Activate` 获取该接口。

**修复**：
```rust
device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
```

### 4. 断开后重连失败 → `permission denied: access denied`

**现象**：点"断开连接"后再点"连接"，fe95 服务的特征发现报 `permission denied`，程序判断"不是小米手环"。

**根因**：`bluest` 在 Windows 上的 `disconnect_device()` 是**空操作**（Windows 自动管理连接）。设备在系统层面一直连着，旧 GATT 会话没有释放，复用旧设备对象时特征访问被拒。

**修复**：
1. 断开时从扫描缓存中移除设备对象，让其引用归零
2. 重连时优先用 `open_device_by_id` 创建全新设备对象
3. 重连前等待设备真正断开（轮询 `is_connected()`，最长 5 秒）

### 5. 命令消息缺少 `secret` 字段 → "访问密钥不匹配"

**现象**：手环端 `send: ok:cmd`，但 PC 返回"访问密钥不匹配"。

**根因**：`hello` 消息带了 secret，但 `cmd` 消息的 `sendCmd()` 函数漏加 `secret` 字段，PC 端校验时空串≠配置值。

**修复**：`sendCmd` 构造消息时加上 `secret: CONFIG.secret`。

### 6. ThirdpartyApp 认领时序

**现象**：手环的 `REQUEST_PHONE_APP_STATUS` 有时收不到 PC 的 `SYNC_PHONE_APP_STATUS` 应答，导致桥接层认为"未连接"。

**修复**：PC 端先 `LAUNCH_APP` 拉起应用，等待 2.5 秒让桥接层激活，再发 `SYNC` 认领包，最后补发一次探测消息。

### 7. Windows 配对弹窗导致 GATT 挂起

**现象**：读取 `0050` 特征或订阅某些特征时，Windows 弹出配对确认框，确认后 GATT 操作全部挂起。

**根因**：小米手环的部分特征触发系统配对流程，但本项目用 AuthKey 在协议层加密，不需要系统配对。

**修复**：不读 `0050` 特征，不主动配对，直接用 fe95 的 `005f`/`005e` 通道。

### 8. `getReadyState` 不是函数

**现象**：诊断行显示 `ready: ex:not a function`。

**说明**：部分手环固件不支持 `getReadyState` API，不影响主链路（`evt: open` 已触发即可），可忽略。

## 支持的命令

| 命令 | 说明 |
|------|------|
| `vol_up` / `vol_down` | 音量增/减（步长由配置决定） |
| `vol_mute` | 静音切换 |
| `sleep` | 电脑睡眠 |
| `shutdown` | 关机（可被 `abort` 取消） |
| `restart` | 重启（可被 `abort` 取消） |
| `abort` | 取消待执行的关机/重启 |
| `alt_tab` / `alt_f4` | 发送 Alt+Tab / Alt+F4 |
| `run:<序号>` | 执行电脑端配置的 CMD 命令（序号对应运行菜单项） |
| `ci_notify` | 触发 ClassIsland 自动化 |
| `notify:<ID>` | 旧版通知项命令（兼容旧手环 rpk） |
| `lock` | 锁屏 |

## 参考资料

- 小米 interconnect 协议与 ThirdpartyApp 行为说明见公开文档
- `docs-ref/ab-modules/` 已包含 `corelib`、`pb`、`vivo_msgpack`（AGPL-3.0）

## 许可证

本项目以 **GNU Affero General Public License v3.0（AGPL-3.0）** 发布，完整文本见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。

包含来自 AstroBox-NG 的 AGPL-3.0 组件：

- `corelib`（AstroBox-NG-Module-Core）
- `pb`
- `vivo_msgpack`

版权归 **AstralSight Studios** 所有，项目地址：<https://github.com/AstralSightStudios/AstroBox-NG>。

> 本项目为非官方项目，与小米（Xiaomi）及 ClassIsland 无任何关联。
