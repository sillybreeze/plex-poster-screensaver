//! 托盘菜单「自定义暂停时长」的小输入框。
//!
//! 直接用一个内存里的 `DLGTEMPLATE` 调 `DialogBoxIndirectParamW`：只有说明文字、
//! 分钟输入框和确定/取消两个按钮，不需要额外的资源文件。

use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::SS_LEFT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    DialogBoxIndirectParamW, EndDialog, GetDlgItem, GetDlgItemTextW, MessageBoxW,
    SendDlgItemMessageW, SetDlgItemInt, SetForegroundWindow, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    DLGTEMPLATE, DS_CENTER, DS_MODALFRAME, DS_SETFONT, ES_NUMBER, IDCANCEL, IDOK, MB_ICONWARNING,
    MB_OK, WM_CLOSE, WM_COMMAND, WM_INITDIALOG, WS_CAPTION, WS_CHILD, WS_POPUP, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

/// 允许的暂停时长（分钟），最长 24 小时（与 `--idle` 的上限一致）。
pub const MIN_MINUTES: u32 = 1;
pub const MAX_MINUTES: u32 = 1440;
/// 上次在自定义框里输入的时长；没输过时默认 1 小时。
static LAST_MINUTES: AtomicU32 = AtomicU32::new(60);

pub fn last_minutes() -> u32 {
    LAST_MINUTES
        .load(Ordering::Relaxed)
        .clamp(MIN_MINUTES, MAX_MINUTES)
}

fn remember_minutes(minutes: u32) {
    LAST_MINUTES.store(minutes.clamp(MIN_MINUTES, MAX_MINUTES), Ordering::Relaxed);
}

/// 解析输入框里的分钟数：只接受纯数字，且必须落在 `MIN_MINUTES..=MAX_MINUTES`。
pub fn parse_minutes(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let minutes: u32 = text.parse().ok()?;
    (MIN_MINUTES..=MAX_MINUTES)
        .contains(&minutes)
        .then_some(minutes)
}

const ID_EDIT: i32 = 1001;
/// `EM_SETSEL` / `EM_SETLIMITTEXT`（winuser.h）；项目没启用 Win32_UI_Controls feature。
const EM_SETSEL: u32 = 0x00b1;
const EM_SETLIMITTEXT: u32 = 0x00c5;

/// 内建控件类原子：按钮 / 编辑框 / 静态文本。
const CLASS_BUTTON: u16 = 0x0080;
const CLASS_EDIT: u16 = 0x0081;
const CLASS_STATIC: u16 = 0x0082;

/// 弹出自定义暂停时长的输入框；返回 `None` 表示用户取消。
pub fn ask_minutes(owner: HWND) -> Option<u32> {
    let template = dialog_template();
    let module = unsafe { GetModuleHandleW(None) }.ok()?;
    let result = unsafe {
        DialogBoxIndirectParamW(
            HINSTANCE(module.0),
            template.as_ptr() as *const DLGTEMPLATE,
            owner,
            Some(dialog_proc),
            LPARAM(last_minutes() as isize),
        )
    };
    let minutes = u32::try_from(result).ok().filter(|m| *m >= MIN_MINUTES)?;
    remember_minutes(minutes);
    Some(minutes)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn push16(buf: &mut Vec<u16>, value: u16) {
    buf.push(value);
}

fn push32(buf: &mut Vec<u16>, value: u32) {
    buf.push((value & 0xffff) as u16);
    buf.push((value >> 16) as u16);
}

fn push_i16(buf: &mut Vec<u16>, value: i16) {
    buf.push(value as u16);
}

fn push_text(buf: &mut Vec<u16>, text: &str) {
    buf.extend(text.encode_utf16());
    buf.push(0);
}

/// `DLGTEMPLATE`/`DLGITEMTEMPLATE` 的每个条目都要按 DWORD 对齐。
fn align4(buf: &mut Vec<u16>) {
    if buf.len() % 2 == 1 {
        buf.push(0);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_item(
    buf: &mut Vec<u16>,
    style: u32,
    x: i16,
    y: i16,
    cx: i16,
    cy: i16,
    id: u16,
    class_atom: u16,
    text: &str,
) {
    align4(buf);
    push32(buf, style);
    push32(buf, 0); // dwExtendedStyle
    push_i16(buf, x);
    push_i16(buf, y);
    push_i16(buf, cx);
    push_i16(buf, cy);
    push16(buf, id);
    // 0xFFFF 表示后面是内建控件类的原子，而不是类名字符串。
    push16(buf, 0xffff);
    push16(buf, class_atom);
    push_text(buf, text);
    push16(buf, 0); // 无创建数据
}

/// 生成「自定义暂停时长」对话框的模板（对话框单位）。
fn dialog_template() -> Vec<u16> {
    let style: u32 = WS_POPUP.0
        | WS_CAPTION.0
        | WS_SYSMENU.0
        | DS_MODALFRAME as u32
        | DS_CENTER as u32
        | DS_SETFONT as u32;

    let mut buf: Vec<u16> = Vec::new();
    push32(&mut buf, style);
    push32(&mut buf, 0); // dwExtendedStyle
    push16(&mut buf, 4); // cdit：说明、输入框、确定、取消
    push_i16(&mut buf, 0); // x
    push_i16(&mut buf, 0); // y
    push_i16(&mut buf, 260); // cx
    push_i16(&mut buf, 96); // cy
    push16(&mut buf, 0); // 菜单：无
    push16(&mut buf, 0); // 窗口类：默认
    push_text(&mut buf, "自定义暂停时长");
    // DS_SETFONT：字号 + 字体名
    push16(&mut buf, 9);
    push_text(&mut buf, "Microsoft YaHei UI");

    let label_style = WS_CHILD.0 | WS_VISIBLE.0 | SS_LEFT.0;
    let edit_style = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_NUMBER as u32;
    let button_style = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0;

    push_item(
        &mut buf,
        label_style,
        10,
        10,
        240,
        14,
        0,
        CLASS_STATIC,
        "暂停自动触发多少分钟？（1–1440）",
    );
    push_item(
        &mut buf,
        edit_style,
        10,
        30,
        80,
        16,
        ID_EDIT as u16,
        CLASS_EDIT,
        "",
    );
    push_item(
        &mut buf,
        button_style | BS_DEFPUSHBUTTON as u32,
        130,
        64,
        56,
        16,
        IDOK.0 as u16,
        CLASS_BUTTON,
        "确定",
    );
    push_item(
        &mut buf,
        button_style | BS_PUSHBUTTON as u32,
        194,
        64,
        56,
        16,
        IDCANCEL.0 as u16,
        CLASS_BUTTON,
        "取消",
    );
    buf
}

fn current_minutes(hdlg: HWND) -> Option<u32> {
    let mut buf = [0u16; 16];
    let len = unsafe { GetDlgItemTextW(hdlg, ID_EDIT, &mut buf) } as usize;
    let text = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
    parse_minutes(&text)
}

unsafe extern "system" fn dialog_proc(
    hdlg: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    match message {
        WM_INITDIALOG => {
            let initial = (lparam.0 as u32).clamp(MIN_MINUTES, MAX_MINUTES);
            let _ = SetDlgItemInt(hdlg, ID_EDIT, initial, BOOL(0));
            let _ = SendDlgItemMessageW(hdlg, ID_EDIT, EM_SETLIMITTEXT, WPARAM(4), LPARAM(0));
            let _ = SendDlgItemMessageW(hdlg, ID_EDIT, EM_SETSEL, WPARAM(0), LPARAM(-1));
            if let Ok(edit) = GetDlgItem(hdlg, ID_EDIT) {
                let _ = SetFocus(edit);
            }
            let _ = SetForegroundWindow(hdlg);
            1
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            if id == IDOK.0 {
                if let Some(minutes) = current_minutes(hdlg) {
                    let _ = EndDialog(hdlg, minutes as isize);
                } else {
                    let text = wide("请输入 1–1440 之间的整数分钟数");
                    let caption = wide("暂停自动触发");
                    let _ = MessageBoxW(
                        hdlg,
                        PCWSTR(text.as_ptr()),
                        PCWSTR(caption.as_ptr()),
                        MB_OK | MB_ICONWARNING,
                    );
                }
                1
            } else if id == IDCANCEL.0 {
                let _ = EndDialog(hdlg, 0);
                1
            } else {
                0
            }
        }
        WM_CLOSE => {
            let _ = EndDialog(hdlg, 0);
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_minutes_accepts_only_digits_in_range() {
        assert_eq!(parse_minutes("15"), Some(15));
        assert_eq!(parse_minutes("  60 "), Some(60));
        assert_eq!(parse_minutes("1"), Some(1));
        assert_eq!(parse_minutes("1440"), Some(1440));

        assert_eq!(parse_minutes("0"), None);
        assert_eq!(parse_minutes("1441"), None);
        assert_eq!(parse_minutes(""), None);
        assert_eq!(parse_minutes("   "), None);
        assert_eq!(parse_minutes("abc"), None);
        assert_eq!(parse_minutes("12abc"), None);
        assert_eq!(parse_minutes("-5"), None);
        assert_eq!(parse_minutes("1.5"), None);
        assert_eq!(parse_minutes("99999999999999999999"), None);
    }

    #[test]
    fn last_minutes_stays_in_range() {
        remember_minutes(1);
        assert_eq!(last_minutes(), 1);
        remember_minutes(0);
        assert_eq!(last_minutes(), MIN_MINUTES);
        remember_minutes(99999);
        assert_eq!(last_minutes(), MAX_MINUTES);
        remember_minutes(30);
        assert_eq!(last_minutes(), 30);
        // 还原默认值，避免影响其它测试。
        remember_minutes(60);
    }

    /// 模板能不能真的创建出对话框、控件是否都在（不进入模态循环）。
    #[test]
    fn dialog_template_creates_real_controls() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateDialogIndirectParamW, DestroyWindow, GetDlgItemTextW as GetText,
        };

        let template = dialog_template();
        let module = unsafe { GetModuleHandleW(None) }.unwrap();
        let hwnd = unsafe {
            CreateDialogIndirectParamW(
                HINSTANCE(module.0),
                template.as_ptr() as *const DLGTEMPLATE,
                HWND::default(),
                Some(dialog_proc),
                LPARAM(45),
            )
        }
        .expect("DLGTEMPLATE 应能创建对话框");
        assert!(!hwnd.0.is_null());

        // 编辑框应存在，并且初值来自 lparam（45 分钟）。
        let mut buf = [0u16; 16];
        let len = unsafe { GetText(hwnd, ID_EDIT, &mut buf) } as usize;
        let initial = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
        assert_eq!(initial, "45");

        // 确定/取消按钮也都在。
        assert!(unsafe { GetDlgItem(hwnd, IDOK.0) }.is_ok());
        assert!(unsafe { GetDlgItem(hwnd, IDCANCEL.0) }.is_ok());

        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
