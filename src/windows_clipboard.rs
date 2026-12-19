use anyhow::{bail, Result};
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

pub fn copy_text(text: &str) -> Result<()> {
    let text = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let bytes = text.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            bail!("无法打开 Windows 剪贴板");
        }
        let result = (|| {
            if EmptyClipboard() == 0 {
                bail!("无法清空 Windows 剪贴板");
            }
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if memory.is_null() {
                bail!("无法分配剪贴板内存");
            }
            let destination = GlobalLock(memory);
            if destination.is_null() {
                GlobalFree(memory);
                bail!("无法锁定剪贴板内存");
            }
            std::ptr::copy_nonoverlapping(
                text.as_ptr().cast::<u8>(),
                destination.cast::<u8>(),
                bytes,
            );
            GlobalUnlock(memory);
            if SetClipboardData(CF_UNICODETEXT as u32, memory).is_null() {
                GlobalFree(memory);
                bail!("无法写入 Windows 剪贴板");
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}
