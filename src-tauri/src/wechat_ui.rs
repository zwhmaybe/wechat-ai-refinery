//! 微信窗口唤起 + 会话搜索 + 按日期定位（Win32 直调）
//!
//! 旧实现走 powershell + System.Windows.Forms.SendKeys，三个死穴：
//!   1. 微信最小化到托盘时 `Get-Process Weixin` 的 MainWindowHandle 为 0，
//!      脚本直接 exit 1，前端却照样显示"已定位"；
//!   2. SetForegroundWindow 被前台锁拒绝时脚本忽略了返回值；
//!   3. SendKeys 发中文依赖输入法/键盘布局，群名经常丢字。
//!
//! 本模块（全部在真机微信 4.2.1.52 上实测过）：
//!   1. EnumWindows 按 pid + 类名选主窗口（Qt***QWindowIcon + 标题"微信"）；
//!      WxTrayIconMessageWindow 等辅助窗口硬排除（否则会弹出一个全白空窗）；
//!   2. ShowWindow(SW_RESTORE) + ALT 键唤醒前台许可 + AttachThreadInput 抢前台，
//!      轮询断言 GetForegroundWindow；**没抢到前台就一个键都不发**；
//!   3. 窗口越界时先挪回屏幕内；
//!   4. 点击左上角搜索框 → 剪贴板粘贴群名 → 回车进会话；
//!   5. 可选：再点搜索框 → 清空 → 键入 `YYYY-MM-DD` → 回车，
//!      微信用日期搜索列出当天消息（含发送人），点一条即跳转到原消息。

#[cfg(windows)]
pub use imp::*;

/// 非 Windows 平台桩（项目实际只跑 Windows，这里仅保证跨平台编译不炸）
#[cfg(not(windows))]
pub use stub::*;

#[cfg(not(windows))]
mod stub {
    use serde::Serialize;

    #[derive(Serialize, Clone)]
    pub struct OpenChatResult {
        pub ok: bool,
        pub foregrounded: bool,
        pub search_sent: bool,
        pub hwnd: isize,
        pub pid: u32,
        pub message: String,
    }

    pub fn open_chat(_session_name: &str, _search_date: Option<&str>) -> OpenChatResult {
        OpenChatResult {
            ok: false,
            foregrounded: false,
            search_sent: false,
            hwnd: 0,
            pid: 0,
            message: "unsupported".into(),
        }
    }
}

#[cfg(windows)]
mod imp {
    use serde::Serialize;
    use std::time::Duration;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, RECT};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        mouse_event, SendInput, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, VIRTUAL_KEY, VK_CONTROL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetClassNameW, GetForegroundWindow, GetSystemMetrics,
        GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, SetCursorPos, SetForegroundWindow,
        SetWindowPos, ShowWindow, SM_CXSCREEN, SM_CYSCREEN, SWP_NOZORDER, SW_RESTORE,
    };

    #[derive(Serialize, Clone)]
    pub struct OpenChatResult {
        pub ok: bool,
        pub foregrounded: bool,
        pub search_sent: bool,
        pub hwnd: isize,
        pub pid: u32,
        pub message: String,
    }

    struct WinSearch {
        pids: Vec<u32>,
        /// (hwnd, area, rank)
        best: Option<(HWND, i64, i32)>,
    }

    /// 窗口优先级（微信 4.x 实测）：
    ///   主窗口   class=Qt***QWindowIcon   title=微信      ← rank 3
    ///   其他Qt窗 class=Qt***QWindowIcon   title=Weixin    ← rank 2
    ///   托盘消息 class=Qt***WxTrayIconMessageWindowClass  ← 硬排除
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let s = &mut *(lparam.0 as *mut WinSearch);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if !s.pids.contains(&pid) {
            return BOOL(1);
        }

        let mut cls_buf = [0u16; 256];
        let cls_len = GetClassNameW(hwnd, &mut cls_buf);
        let class = String::from_utf16_lossy(&cls_buf[..cls_len.max(0) as usize]);

        let mut ttl_buf = [0u16; 256];
        let ttl_len = GetWindowTextW(hwnd, &mut ttl_buf);
        let title = String::from_utf16_lossy(&ttl_buf[..ttl_len.max(0) as usize]);

        if class.contains("TrayIconMessageWindow")
            || class.contains("TrayIcon")
            || title.contains("TrayIconMessageWindow")
            || class.contains("PowerMessageWindow")
            || class.contains("SystemMessageWindow")
        {
            return BOOL(1);
        }

        let rank: i32 = if class.contains("QWindowIcon") && title == "微信" {
            3
        } else if class.contains("QWindowIcon") {
            2
        } else {
            1
        };

        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let w = (r.right - r.left) as i64;
            let h = (r.bottom - r.top) as i64;
            let big_enough = if rank >= 2 {
                w >= 300 && h >= 200
            } else {
                w >= 400 && h >= 300
            };
            if big_enough {
                let area = w * h;
                let better = match s.best {
                    None => true,
                    Some((_, best_area, best_rank)) => {
                        rank > best_rank || (rank == best_rank && area > best_area)
                    }
                };
                if better {
                    s.best = Some((hwnd, area, rank));
                }
            }
        }
        BOOL(1)
    }

    fn find_main_window(pids: &[u32]) -> Option<(HWND, u32)> {
        if pids.is_empty() {
            return None;
        }
        let mut s = WinSearch {
            pids: pids.to_vec(),
            best: None,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_proc), LPARAM(&mut s as *mut _ as isize));
        }
        s.best.map(|(h, _, _)| {
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(h, Some(&mut pid));
            }
            (h, pid)
        })
    }

    /// 窗口跑到屏幕外时挪回 (40,40)，否则搜索框坐标会点空
    fn ensure_on_screen(hwnd: HWND) {
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return;
        }
        let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w < 900 || h < 600 || r.left < 0 || r.top < 0 || r.right > sw || r.bottom > sh {
            let nw = w.min(sw - 80).max(900);
            let nh = h.min(sh - 120).max(600);
            unsafe {
                let _ = SetWindowPos(hwnd, None, 40, 40, nw, nh, SWP_NOZORDER);
            }
            std::thread::sleep(Duration::from_millis(350));
        }
    }

    /// 拉起并抢前台。ALT 键先唤醒"前台许可"（对 Electron/UWP 前台窗口尤其必要），
    /// 然后 AttachThreadInput + SetForegroundWindow，每轮 150ms，最多 10 轮。
    fn force_foreground(hwnd: HWND) -> bool {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        std::thread::sleep(Duration::from_millis(200));
        for _ in 0..10 {
            unsafe {
                if GetForegroundWindow() == hwnd {
                    return true;
                }
            }
            // ALT 按下/抬起：让系统认为用户正在交互，解除前台锁定
            let alt = VIRTUAL_KEY(0x12);
            key(alt, false);
            key(alt, true);
            std::thread::sleep(Duration::from_millis(80));
            unsafe {
                let fg = GetForegroundWindow();
                let fg_tid = GetWindowThreadProcessId(fg, None);
                let cur_tid = GetCurrentThreadId();
                let attached = AttachThreadInput(cur_tid, fg_tid, true);
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                if attached.as_bool() {
                    let _ = AttachThreadInput(cur_tid, fg_tid, false);
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        unsafe { GetForegroundWindow() == hwnd }
    }

    #[allow(dead_code)]
    fn key(vk: VIRTUAL_KEY, up: bool) {
        let mut inp = INPUT::default();
        inp.r#type = INPUT_KEYBOARD;
        unsafe {
            inp.Anonymous.ki = KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            };
            // 注意：INPUT 结构由 windows crate 保证与 Win32 一致（40 字节），
            // 手写 C 结构时 size 不对会直接 SendInput 返回 0 / err=87。
            SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
        }
    }

    #[allow(dead_code)]
    fn chord(vk: VIRTUAL_KEY) {
        key(VK_CONTROL, false);
        std::thread::sleep(Duration::from_millis(30));
        key(vk, false);
        std::thread::sleep(Duration::from_millis(30));
        key(vk, true);
        std::thread::sleep(Duration::from_millis(30));
        key(VK_CONTROL, true);
    }

    #[allow(dead_code)]
    fn click(x: i32, y: i32) {
        unsafe {
            let _ = SetCursorPos(x, y);
        }
        std::thread::sleep(Duration::from_millis(80));
        unsafe {
            mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        }
        std::thread::sleep(Duration::from_millis(50));
        unsafe {
            mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
        }
    }

    /// 日期只含数字与 '-'，直接按 VK 敲，不依赖剪贴板/输入法
    #[allow(dead_code)]
    fn type_date(s: &str) {
        for ch in s.chars() {
            let vk = match ch {
                '0'..='9' => ch as u16,
                '-' => 0xBD, // VK_OEM_MINUS
                _ => continue,
            };
            key(VIRTUAL_KEY(vk), false);
            std::thread::sleep(Duration::from_millis(40));
            key(VIRTUAL_KEY(vk), true);
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    /// CF_UNICODETEXT = 13
    #[allow(dead_code)]
    fn set_clipboard_text(text: &str) -> Result<(), String> {
        unsafe {
            OpenClipboard(None).map_err(|e| e.message())?;
            let _ = EmptyClipboard();
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let h: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).map_err(|e| e.message())?;
            if h.is_invalid() {
                let _ = CloseClipboard();
                return Err("GlobalAlloc 失败".into());
            }
            let p = GlobalLock(h);
            if p.is_null() {
                let _ = CloseClipboard();
                return Err("GlobalLock 失败".into());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p as *mut u16, wide.len());
            let _ = GlobalUnlock(h);
            let res = SetClipboardData(13, Some(HANDLE(h.0)));
            let _ = CloseClipboard();
            res.map_err(|e| e.message())?;
            Ok(())
        }
    }

    #[allow(dead_code)]
    fn search_box_pos(hwnd: HWND) -> Option<(i32, i32)> {
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return None;
        }
        // 微信 4.x：搜索框固定在左侧栏顶部，相对窗口 (138, 84)
        Some((r.left + 138, r.top + 84))
    }

    /// 降级版（2026-12-14）：只把微信窗口召到前台并给出搜索提示，
    /// 不再发送任何按键 / 不写剪贴板 / 不模拟点击（去掉了 SendInput 注入面）。
    pub fn open_chat(session_name: &str, search_date: Option<&str>) -> OpenChatResult {
        let pids = crate::wechat::find_weixin_pids();
        if pids.is_empty() {
            return OpenChatResult {
                ok: false,
                foregrounded: false,
                search_sent: false,
                hwnd: 0,
                pid: 0,
                message: "微信未运行：请先启动并登录微信".into(),
            };
        }
        let Some((hwnd, pid)) = find_main_window(&pids) else {
            return OpenChatResult {
                ok: false,
                foregrounded: false,
                search_sent: false,
                hwnd: 0,
                pid: pids[0],
                message: "微信在运行但没找到主窗口：请在托盘图标上点开微信一次，再重试".into(),
            };
        };
        ensure_on_screen(hwnd);
        let foregrounded = force_foreground(hwnd);
        let mut hint = format!("请手动在微信搜索框输入会话名：{session_name}");
        if let Some(date) = search_date {
            if !date.is_empty() {
                hint.push_str(&format!("，再按日期 {date} 搜索当天消息"));
            }
        }
        OpenChatResult {
            ok: foregrounded,
            foregrounded,
            search_sent: false,
            hwnd: hwnd.0 as isize,
            pid,
            message: if foregrounded {
                format!("已把微信召到前台（未发送任何按键）。{hint}")
            } else {
                format!("微信窗口未能置前（前台锁/权限限制），请手动切到微信。{hint}")
            },
        }
    }
}
