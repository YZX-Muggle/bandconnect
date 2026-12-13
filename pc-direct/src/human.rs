// 错误 -> 自然语言提示
use bluest::error::ErrorKind;

use crate::model::AdapterReport;

pub fn no_adapter() -> String {
    "系统蓝牙适配器不可用。请点“重新检测”查看具体原因和下一步建议。".to_string()
}

/// 系统层蓝牙信息（不依赖 WinRT，用 PnP/服务/注册表补充判断）
#[derive(Debug, Clone, Default)]
pub struct BtSysInfo {
    /// Windows 蓝牙服务状态：Running / Stopped / 未知
    pub service_status: String,
    /// 服务启动类型注册表值：2=自动 3=手动 4=禁用
    pub service_start: Option<u32>,
    /// 在线的系统蓝牙类设备（已排除 BTHLEDEVICE/BTHENUM 这类配对设备壳）
    pub bluetooth_devices: Vec<String>,
    /// 在线且与厂商专用 dongle 匹配的设备（VID_33FA，即 EM-BT01/BRTLink）
    pub vendor_devices: Vec<String>,
    /// 厂商专用驱动（brtlinkusb）是否正在运行
    pub vendor_driver_running: bool,
    /// 探测过程自身的错误
    pub probe_error: Option<String>,
}

/// 读取系统蓝牙硬件/服务状态。只在适配器不可用时调用。
/// 全部使用本地系统接口（设备管理器 API + 服务控制器 + 注册表），不启动外部进程。
pub fn probe_bt_system() -> BtSysInfo {
    #[cfg(windows)]
    {
        sys::probe()
    }
    #[cfg(not(windows))]
    {
        BtSysInfo::default()
    }
}

#[cfg(windows)]
mod sys {
    use windows::core::PCWSTR;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
        SetupDiGetDeviceInstanceIdW, DIGCF_ALLCLASSES, DIGCF_PRESENT, GUID_DEVCLASS_BLUETOOTH,
        SP_DEVINFO_DATA,
    };
    use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
        REG_DWORD,
    };
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
        SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
    };

    use super::BtSysInfo;

    /// EM-BT01 / BARROT 专用 dongle 的 USB 硬件 ID
    const VENDOR_HW_ID: &str = "VID_33FA&PID_0001";

    pub(super) fn probe() -> BtSysInfo {
        let service_status = service_state("bthserv").map(state_text).unwrap_or_default();
        let service_start = reg_dword(r"SYSTEM\CurrentControlSet\Services\bthserv", "Start");

        let mut info = BtSysInfo {
            service_status,
            service_start,
            vendor_driver_running: service_state("brtlinkusb") == Some(4),
            ..Default::default()
        };

        // 蓝牙类里只有“真实在线的硬件”会被 DIGCF_PRESENT 返回；
        // BTHENUM/BTHLEDEVICE 是已配对设备的壳，不代表本机有适配器。
        match present_devices(Some(&GUID_DEVCLASS_BLUETOOTH)) {
            Ok(list) => {
                info.bluetooth_devices = list
                    .into_iter()
                    .filter(|id| !id.starts_with("BTHLEDEVICE") && !id.starts_with("BTHENUM"))
                    .collect();
            }
            Err(e) => info.probe_error = Some(format!("读取蓝牙设备列表失败：{e}")),
        }

        // 厂商专用 dongle 属于厂商私有设备类，不在蓝牙类里，需要全量枚举后按硬件 ID 匹配。
        match present_devices(None) {
            Ok(list) => {
                info.vendor_devices = list
                    .into_iter()
                    .filter(|id| id.contains(VENDOR_HW_ID))
                    .collect();
            }
            Err(e) => {
                if info.probe_error.is_none() {
                    info.probe_error = Some(format!("读取 USB 设备列表失败：{e}"));
                }
            }
        }

        info
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 枚举“当前在线”的设备实例 ID；class_guid 为 None 时枚举所有设备类。
    fn present_devices(class_guid: Option<&windows::core::GUID>) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        unsafe {
            // 不指定设备类时 SetupAPI 要求同时给 DIGCF_ALLCLASSES，否则报参数错误。
            let flags = if class_guid.is_some() {
                DIGCF_PRESENT
            } else {
                DIGCF_PRESENT | DIGCF_ALLCLASSES
            };
            let set = SetupDiGetClassDevsW(
                class_guid.map(|g| g as *const windows::core::GUID),
                PCWSTR::null(),
                HWND::default(),
                flags,
            )
            .map_err(|e| e.message().to_string())?;

            let mut index = 0u32;
            loop {
                let mut data = SP_DEVINFO_DATA {
                    cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInfo(set, index, &mut data).is_err() {
                    break;
                }
                let mut buf = [0u16; 512];
                if SetupDiGetDeviceInstanceIdW(set, &data, Some(&mut buf), None).is_ok() {
                    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    out.push(String::from_utf16_lossy(&buf[..len]));
                }
                index += 1;
            }
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
        Ok(out)
    }

    /// 查询服务当前状态（1=已停止 2=启动中 3=停止中 4=运行中 ...）。
    fn service_state(name: &str) -> Option<u32> {
        let wide_name = wide(name);
        unsafe {
            let mgr = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).ok()?;
            let svc = OpenServiceW(
                mgr,
                PCWSTR::from_raw(wide_name.as_ptr()),
                SERVICE_QUERY_STATUS,
            )
            .ok();
            let state = if let Some(svc) = svc {
                let mut status = SERVICE_STATUS_PROCESS::default();
                let mut needed = 0u32;
                let bytes = std::slice::from_raw_parts_mut(
                    &mut status as *mut SERVICE_STATUS_PROCESS as *mut u8,
                    std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
                );
                let ok = QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed)
                    .is_ok();
                let _ = CloseServiceHandle(svc);
                ok.then_some(status.dwCurrentState.0)
            } else {
                None
            };
            let _ = CloseServiceHandle(mgr);
            state
        }
    }

    fn state_text(state: u32) -> String {
        match state {
            1 => "Stopped",
            2 => "StartPending",
            3 => "StopPending",
            4 => "Running",
            5 => "ContinuePending",
            6 => "PausePending",
            7 => "Paused",
            _ => "",
        }
        .to_string()
    }

    /// 读取注册表里的 DWORD 值（例如服务的 Start：2=自动 3=手动 4=已禁用）。
    fn reg_dword(path: &str, name: &str) -> Option<u32> {
        let wide_path = wide(path);
        let wide_name = wide(name);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR::from_raw(wide_path.as_ptr()),
                0,
                KEY_READ,
                &mut hkey,
            ) != ERROR_SUCCESS
            {
                return None;
            }
            let mut data = 0u32;
            let mut size = 4u32;
            let mut ty = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
            let rc = RegQueryValueExW(
                hkey,
                PCWSTR::from_raw(wide_name.as_ptr()),
                None,
                Some(&mut ty),
                Some(&mut data as *mut u32 as *mut u8),
                Some(&mut size),
            );
            let _ = RegCloseKey(hkey);
            (rc == ERROR_SUCCESS && ty == REG_DWORD && size == 4).then_some(data)
        }
    }
}

fn start_text(v: Option<u32>) -> &'static str {
    match v {
        Some(2) => "自动",
        Some(3) => "手动",
        Some(4) => "已禁用",
        _ => "未知",
    }
}

fn status_text(s: &str) -> &'static str {
    match s {
        "Running" => "正在运行",
        "Stopped" => "已停止",
        "StartPending" => "正在启动",
        "StopPending" => "正在停止",
        "Paused" => "已暂停",
        "ContinuePending" | "PausePending" => "状态切换中",
        _ => "未知",
    }
}

/// 把 WinRT 结果 + 系统探测结果分层成一条人能看懂的建议。
pub fn adapter_report(available: bool, sys: &BtSysInfo) -> AdapterReport {
    if available {
        return AdapterReport {
            available: true,
            summary: "已检测到可用的系统蓝牙适配器。".to_string(),
            diagnostics: diagnostics_text(true, sys, "Windows 原生蓝牙可用"),
        };
    }

    let service_disabled =
        sys.service_start == Some(4) || sys.service_status.to_ascii_lowercase().contains("disabled");
    let service_stopped = sys.service_status.to_ascii_lowercase().contains("stopped");
    let vendor = !sys.vendor_devices.is_empty();
    let real_hw = !sys.bluetooth_devices.is_empty();

    let (summary, cause) = if vendor {
        let service_note = if service_disabled {
            "，Windows 蓝牙服务也被关闭了"
        } else if service_stopped {
            "，Windows 蓝牙服务也没有运行"
        } else {
            ""
        };
        if sys.vendor_driver_running {
            (
                format!(
                    "这台电脑的系统蓝牙不可用：现在插着的 EM-BT01 由专用驱动接管{service_note}，\
                     系统不能把它当普通蓝牙用。要用直连器，请拔掉 EM-BT01，\
                     改用电脑自带或普通 USB 蓝牙适配器，然后点“重新检测”；\
                     如果必须用 EM-BT01，请改用手机中继方案。"
                ),
                "厂商专用蓝牙设备占用（EM-BT01 / VID_33FA），系统蓝牙栈不可用",
            )
        } else {
            (
                "这台电脑插着 EM-BT01 专用蓝牙设备，它不是普通的系统蓝牙适配器，直连器用不了。\
                 请拔掉它，换用电脑自带蓝牙或普通 USB 蓝牙适配器，然后点“重新检测”。"
                    .to_string(),
                "检测到厂商专用蓝牙设备（EM-BT01 / VID_33FA），系统蓝牙栈不可用",
            )
        }
    } else if service_disabled {
        (
            "这台电脑的 Windows 蓝牙服务被关闭了，系统不会把蓝牙交给直连器。\
             请打开“服务”，把“蓝牙支持服务”设为手动或自动并启动，然后点“重新检测”。"
                .to_string(),
            "Windows 蓝牙服务已禁用",
        )
    } else if service_stopped {
        (
            "Windows 蓝牙服务当前没有运行。请打开“服务”，启动“蓝牙支持服务”，然后点“重新检测”。"
                .to_string(),
            "Windows 蓝牙服务未运行",
        )
    } else if real_hw {
        (
            "系统能看到蓝牙硬件，但现在用不了。请先确认系统蓝牙开关已打开；\
             如果仍失败，可能是驱动异常，试试更新或重装蓝牙驱动，或换一个适配器。"
                .to_string(),
            "蓝牙硬件存在，但 WinRT 取不到可用适配器",
        )
    } else {
        (
            "这台电脑没有检测到蓝牙硬件。请确认电脑有内置蓝牙，或插上普通 USB 蓝牙适配器\
             （不要用 EM-BT01 这类专用设备），然后点“重新检测”。"
                .to_string(),
            "没有在线的系统蓝牙硬件",
        )
    };

    AdapterReport {
        available: false,
        summary,
        diagnostics: diagnostics_text(false, sys, cause),
    }
}

fn diagnostics_text(available: bool, sys: &BtSysInfo, cause: &str) -> String {
    let mut s = String::new();
    s.push_str("[蓝牙诊断]\n");
    s.push_str(&format!(
        "系统蓝牙（Windows 运行时）：{}\n",
        if available { "可用" } else { "不可用" }
    ));
    s.push_str(&format!(
        "Windows 蓝牙服务：状态={}，启动类型={}\n",
        status_text(&sys.service_status),
        start_text(sys.service_start)
    ));
    s.push_str(&format!(
        "在线系统蓝牙类设备：{}\n",
        if sys.bluetooth_devices.is_empty() {
            "无".to_string()
        } else {
            sys.bluetooth_devices.join(", ")
        }
    ));
    s.push_str(&format!(
        "厂商专用设备（VID_33FA）：{}\n",
        if sys.vendor_devices.is_empty() {
            "无".to_string()
        } else {
            sys.vendor_devices.join(", ")
        }
    ));
    s.push_str(&format!(
        "厂商专用驱动（brtlinkusb）：{}\n",
        if sys.vendor_driver_running {
            "正在运行（设备被其独占）"
        } else {
            "未运行或未安装"
        }
    ));
    if let Some(e) = &sys.probe_error {
        s.push_str(&format!("系统信息探测失败：{e}\n"));
    }
    s.push_str(&format!("结论：{cause}\n"));
    s.push_str(
        "说明：直连器依赖 Windows 原生蓝牙（WinRT/BLE）。EM-BT01 这类厂商专用 dongle \
         由其驱动独占，不能当作系统蓝牙适配器使用。\n",
    );
    s
}

pub fn ble(err: bluest::Error) -> String {
    let detail = err.message().to_string();
    let hint = match err.kind() {
        ErrorKind::AdapterUnavailable => no_adapter(),
        ErrorKind::NotFound => {
            "找不到目标设备，请重新扫描，并确认手环有电、在电脑附近。".to_string()
        }
        ErrorKind::NotConnected => {
            "与手环的连接已断开，请重新连接。".to_string()
        }
        ErrorKind::NotSupported => {
            "这台设备或这个蓝牙适配器不支持所需的功能。".to_string()
        }
        ErrorKind::InvalidParameter => {
            "发给手环的数据格式有问题，请重新连接后再试。".to_string()
        }
        ErrorKind::Timeout => {
            "手环响应超时了，请让手环靠近电脑后重试。".to_string()
        }
        ErrorKind::NotAuthorized => {
            "系统拒绝了蓝牙访问，请在系统设置里允许本软件使用蓝牙。".to_string()
        }
        ErrorKind::ConnectionFailed => {
            "连接手环失败，请确认手环有电、在电脑附近且没有连着手机，然后重试。".to_string()
        }
        ErrorKind::AlreadyScanning => {
            "蓝牙正在扫描中，请稍等几秒。".to_string()
        }
        _ => format!("蓝牙通信出了点问题：{detail}"),
    };
    hint
}

pub fn create_device(err: &anyhow::Error) -> String {
    let chain = err
        .chain()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join(" | ");
    let lower = chain.to_ascii_lowercase();

    if lower.contains("auth") {
        "身份认证失败。常见原因有两个：一是连错了设备（附近可能有同名的耳机/手机，\
         请只选名称带“手环/Band/Mi”的那一项重试）；二是 Authkey 不属于这只手环。\
         如果同一只设备反复失败，请核对 Authkey 后再连。"
            .to_string()
    } else if lower.contains("not received") || lower.contains("timeout") {
        "手环没有完成认证应答，请确认手环在身边、没有连着手机，然后重试。".to_string()
    } else if lower.contains("disconnect") {
        "连接中途断开了，请重新连接。".to_string()
    } else {
        format!("连接失败：{err}")
    }
}
