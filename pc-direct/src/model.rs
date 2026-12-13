// 共享数据模型：设置、后台事件/命令、连接阶段
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NotifyItem {
    /// ClassIsland 自动化 ID（旧版配置，仅用于兼容旧手环命令 notify:<id>）
    pub id: String,
    /// 手环通知菜单里显示的名称
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunItem {
    /// 手环运行菜单里显示的名称
    pub name: String,
    /// 在电脑上通过 cmd /C 执行的命令
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// 小米手环 Authkey（hex 字符串），用于 BLE v2 认证
    pub authkey: String,
    /// 访问密钥（须与手环 config.js 的 secret 一致）；留空表示不校验
    pub secret: String,
    /// ClassIsland 自动化 ID（旧版单条配置，保留以兼容旧手环命令 ci_notify）
    pub ci_automation_id: String,
    /// 旧版通知菜单项（ClassIsland 自动化 ID-名称），仅用于兼容旧手环
    #[serde(default)]
    pub notify_items: Vec<NotifyItem>,
    /// 运行菜单项（名称-CMD 命令），数量不限
    #[serde(default)]
    pub run_items: Vec<RunItem>,
    /// 音量单步幅度（0.0 ~ 1.0）
    pub volume_step: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            authkey: String::new(),
            secret: String::new(),
            ci_automation_id: String::new(),
            notify_items: Vec::new(),
            run_items: Vec::new(),
            volume_step: 0.08,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Scanning,
    Connecting,
    Connected,
}

#[derive(Debug, Clone)]
pub struct AdapterReport {
    /// Windows 原生蓝牙栈是否真的可用（WinRT/BLE 适配器能否取到）
    pub available: bool,
    /// 面向用户的短提示（已按原因分层，可直接放错误横幅）
    pub summary: String,
    /// 复制/写入日志用的完整诊断文本（含系统探测原始信息）
    pub diagnostics: String,
}

/// 扫描到的一台 BLE 设备
#[derive(Debug, Clone)]
pub struct DeviceItem {
    pub addr: String,
    pub name: String,
    /// 广播信号强度（dBm）：只有扫描期才有，Windows 连接后不提供 RSSI
    pub rssi: Option<i16>,
    /// 广播里带小米 fe95 服务：基本可以确定是小米设备，避免选错设备后认证失败
    pub likely_band: bool,
}

#[derive(Debug, Clone)]
pub enum BgEvent {
    Log(String),
    Phase(Phase),
    /// 扫描到的设备列表
    Devices(Vec<DeviceItem>),
    /// 自然语言错误提示
    Error(String),
    /// 蓝牙适配器检测结果（启动时/用户点“重新检测”时上报）
    Adapter(AdapterReport),
    /// 链路意外断开，后台正在自动重连（attempt 从 1 开始）
    Reconnecting {
        attempt: u32,
        max: u32,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum BgCommand {
    /// 只检测蓝牙适配器是否可用，不发起扫描
    CheckAdapter,
    Scan,
    Connect(String),
    /// 内部使用：掉线后由后台触发的自动重连（不重置重试预算）
    Reconnect(String),
    Disconnect,
    UpdateSettings(Settings),
    /// 手动拉起手环上的 PC 遥控快应用（LAUNCH_APP）
    LaunchApp,
    /// 通过 BLE 直接把手环快应用 rpk 安装到手表；空字符串表示自动找最新构建
    InstallApp(String),
}
