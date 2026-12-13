// Windows 本地命令执行：音量 / ClassIsland / 电源
// 所有函数在阻塞线程中调用；错误统一转为自然语言字符串。
use std::os::windows::process::CommandExt;
use windows::core::Interface;
use windows::Win32::Foundation::BOOL;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_F4, VK_MENU, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::HSTRING;

use crate::model::Settings;

const SHUTDOWN_WAIT_SECONDS: u32 = 30;

/// 执行命令字，返回用户可读结果。
pub fn execute(cmd: &str, settings: &Settings) -> Result<String, String> {
    match cmd {
        "vol_up" => volume_change(settings.volume_step),
        "vol_down" => volume_change(-settings.volume_step),
        "mute" => mute_toggle(),
        "ci_notify" => classisland_notify(&settings.ci_automation_id),
        "alt_tab" => send_alt_combo(VK_TAB).map(|_| "已切换到下一个窗口".to_string()),
        "alt_f4" => send_alt_combo(VK_F4).map(|_| "已发送 Alt+F4".to_string()),
        "sleep" => sleep_pc(),
        "shutdown" => shutdown_pc(),
        "restart" => restart_pc(),
        "abort" => cancel_shutdown(),
        other if other.starts_with("run:") => run_command(&other["run:".len()..], settings),
        other if other.starts_with("notify:") => notify_item(&other["notify:".len()..], settings),
        other => Err(format!("收到不认识的命令：{other}")),
    }
}

// ---------------- 键盘组合键 ----------------

fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 模拟 Alt + 指定键：先按下 Alt 和目标键，短暂保持后依次松开。
fn send_alt_combo(key: VIRTUAL_KEY) -> Result<(), String> {
    let cbsize = std::mem::size_of::<INPUT>() as i32;
    let down = [key_input(VK_MENU, false), key_input(key, false)];
    let up = [key_input(key, true), key_input(VK_MENU, true)];
    unsafe {
        if SendInput(&down, cbsize) == 0 {
            let _ = SendInput(&up, cbsize);
            return Err("无法发送键盘事件，请确认程序运行在桌面会话中".to_string());
        }
        // 保持 40ms 让系统识别为组合键（瞬间按下松开可能被忽略）
        std::thread::sleep(std::time::Duration::from_millis(40));
        if SendInput(&up, cbsize) == 0 {
            return Err("键盘按键松开失败，请手动按一下 Alt 键恢复".to_string());
        }
    }
    Ok(())
}

// ---------------- 音量 ----------------

unsafe fn endpoint_volume() -> Result<IAudioEndpointVolume, String> {
    // 每个工作线程首次进入时初始化 COM；重复初始化/模式冲突可忽略
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
            format!("无法启动音频服务（系统音频组件不可用）：{e}")
        })?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|_| "找不到默认播放设备，请确认耳机/扬声器已连接并设为默认".to_string())?;
    device
        .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
        .map_err(|e| format!("无法读取音量控制接口：{e}"))
}

fn volume_change(delta: f32) -> Result<String, String> {
    unsafe {
        let vol = endpoint_volume()?;
        let current = vol
            .GetMasterVolumeLevelScalar()
            .map_err(|e| format!("读取当前音量失败：{e}"))?;
        let new = (current + delta).clamp(0.0, 1.0);
        vol.SetMasterVolumeLevelScalar(new, std::ptr::null())
            .map_err(|e| format!("设置音量失败：{e}"))?;
        Ok(format!("音量 {}%", (new * 100.0).round()))
    }
}

fn mute_toggle() -> Result<String, String> {
    unsafe {
        let vol = endpoint_volume()?;
        let muted = vol
            .GetMute()
            .map_err(|e| format!("读取静音状态失败：{e}"))?;
        let is_muted = muted.as_bool();
        vol.SetMute(BOOL(if is_muted { 0 } else { 1 }), std::ptr::null())
            .map_err(|e| format!("设置静音失败：{e}"))?;
        Ok(if is_muted {
            "取消静音".to_string()
        } else {
            "已静音".to_string()
        })
    }
}

// ---------------- ClassIsland ----------------

/// 手环通知菜单项：按 id 查映射名称，再触发对应的自动化。
fn notify_item(id: &str, settings: &Settings) -> Result<String, String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("这一项没有配置 ClassIsland 自动化 ID，请到电脑端设置".to_string());
    }
    let name = settings
        .notify_items
        .iter()
        .find(|i| i.id.trim() == id)
        .map(|i| i.name.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| id.to_string());
    classisland_notify(id)?;
    Ok(format!("已触发通知：{name}"))
}

fn classisland_notify(automation_id: &str) -> Result<String, String> {
    if automation_id.trim().is_empty() {
        return Err("还没有配置 ClassIsland 自动化 ID，请在本软件设置中填写".to_string());
    }
    let uri = format!("classisland://app/api/automation/run/{automation_id}");
    unsafe {
        let ret = ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &HSTRING::from(uri),
            None,
            None,
            SW_SHOWNORMAL,
        );
        if ret.0 as usize > 32 {
            Ok("已触发 ClassIsland 通知".to_string())
        } else {
            Err("无法打开 ClassIsland，请确认它正在运行，并在【设置-应用系统】里勾选了“注册 URL 协议”".to_string())
        }
    }
}

// ---------------- 自定义运行项 ----------------

/// 执行电脑端配置的任意 CMD 命令（隐藏窗口，避免弹出黑框）。
fn run_command(index: &str, settings: &Settings) -> Result<String, String> {
    let index: usize = index
        .trim()
        .parse()
        .map_err(|_| "运行项编号无效，请到电脑端重新保存设置".to_string())?;
    let item = settings
        .run_items
        .iter()
        .filter(|i| !i.command.trim().is_empty())
        .nth(index)
        .ok_or_else(|| "运行项不存在，请到电脑端重新保存设置".to_string())?;
    let command = item.command.trim();
    std::process::Command::new("cmd.exe")
        .args(["/C", command])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .map_err(|e| format!("无法启动命令：{e}"))?;
    let name = if item.name.trim().is_empty() {
        command
    } else {
        item.name.trim()
    };
    Ok(format!("已运行：{name}"))
}

// ---------------- 电源 ----------------

fn shutdown_pc() -> Result<String, String> {
    let status = std::process::Command::new("shutdown")
        .args(["/s", "/t", &SHUTDOWN_WAIT_SECONDS.to_string()])
        .status()
        .map_err(|e| format!("无法执行关机命令：{e}"))?;
    if !status.success() {
        return Err("系统拒绝了关机请求（可能需要管理员权限）".to_string());
    }
    Ok(format!(
        "{SHUTDOWN_WAIT_SECONDS}秒后关机，可在手环电源页点“取消”撤销"
    ))
}

fn restart_pc() -> Result<String, String> {
    let status = std::process::Command::new("shutdown")
        .args(["/r", "/t", &SHUTDOWN_WAIT_SECONDS.to_string()])
        .status()
        .map_err(|e| format!("无法执行重启命令：{e}"))?;
    if !status.success() {
        return Err("系统拒绝了重启请求（可能需要管理员权限）".to_string());
    }
    Ok(format!(
        "{SHUTDOWN_WAIT_SECONDS}秒后重启，可在手环电源页点“取消”撤销"
    ))
}

fn cancel_shutdown() -> Result<String, String> {
    let out = std::process::Command::new("shutdown")
        .args(["/a"])
        .output()
        .map_err(|e| format!("无法取消关机：{e}"))?;
    if out.status.success() {
        Ok("已取消关机/重启".to_string())
    } else {
        Err("当前没有待执行的关机或重启".to_string())
    }
}

fn sleep_pc() -> Result<String, String> {
    // 先回执、后挂起：立刻睡眠会让手环收不到 result 帧，误判“电脑无响应”。
    // 走系统自带的 rundll32，由系统进程内部完成 SetSuspendState 提权，
    // 避免直接调用因缺少 SE_SHUTDOWN_NAME 权限而静默失败。
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(800));
        match std::process::Command::new("rundll32.exe")
            .args(["powrprof.dll,SetSuspendState", "0,1,0"])
            .status()
        {
            Ok(s) if s.success() => {}
            Ok(s) => tracing::warn!("睡眠命令退出码异常：{s}"),
            Err(e) => tracing::warn!("无法启动睡眠命令：{e}"),
        }
    });
    Ok("电脑即将进入睡眠".to_string())
}
